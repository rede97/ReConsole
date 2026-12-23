//! Per-user logon tasks and profile settings, independent of logon-scoped host keys.
use reconsole_platform_windows::ipc;
use reconsole_protocol::valid_name;
use std::io;
use std::path::PathBuf;
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface};

const SOURCE: &str = "ReConsole/user-service/v1";

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // The COM interfaces in Startup are dropped first, on this CLI thread.
        unsafe { CoUninitialize() };
    }
}

pub struct Startup {
    scheduler: ITaskService,
    root: ITaskFolder,
    name: BSTR,
    user: BSTR,
    arguments: BSTR,
    config: PathBuf,
    launcher: PathBuf,
    _apartment: Apartment,
}

pub struct Registration<'a> {
    _owner: &'a Startup,
    pub enabled: bool,
    pub allow_ssh: bool,
    task: IRegisteredTask,
}

impl Startup {
    pub fn open(service: &str) -> io::Result<Self> {
        if !valid_name(service) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let service = service.to_ascii_lowercase();
        let (user, profile) = ipc::service_user()?;
        let config = profile
            .join(".reconsole")
            .join(format!("service-{service}.json"));
        let name = BSTR::from(format!("ReConsole-{user}-{service}"));
        let launcher = std::env::current_exe()?.with_file_name("reconsole-login.exe");
        // SAFETY: initialize the calling thread before creating any COM object.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let apartment = Apartment;
            let scheduler: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            scheduler.Connect(&empty, &empty, &empty, &empty)?;
            let root = scheduler.GetFolder(&BSTR::from("\\"))?;
            Ok(Self {
                scheduler,
                root,
                name,
                user: user.into(),
                arguments: BSTR::from(format!("--service {service}")),
                config,
                launcher,
                _apartment: apartment,
            })
        }
    }

    pub fn name(&self) -> String {
        self.name.to_string()
    }

    pub fn config_path(&self) -> &std::path::Path {
        &self.config
    }

    fn read_config(&self) -> io::Result<bool> {
        let file = std::fs::File::open(&self.config)?;
        let value: serde_json::Value = serde_json::from_reader(file)?;
        value["allow_ssh"].as_bool().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected boolean allow_ssh in {}", self.config.display()),
            )
        })
    }

    fn save_config(&self, allow_ssh: bool) -> io::Result<()> {
        use std::fs;
        use std::io::Write;
        let dir = self.config.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut config = match fs::File::open(&self.config) {
            Ok(file) => {
                serde_json::from_reader::<_, serde_json::Map<String, serde_json::Value>>(file)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::Map::new(),
            Err(e) => return Err(e),
        };
        config.insert("allow_ssh".into(), allow_ssh.into());
        let temp = self
            .config
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file = fs::File::create_new(&temp)?;
        let result = (|| {
            serde_json::to_writer_pretty(&mut file, &config)?;
            writeln!(file)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.config)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn path(&self) -> io::Result<BSTR> {
        // The scheduler expands environment variables in Exec actions.
        let path = self
            .launcher
            .to_str()
            .filter(|p| !p.contains('%') && !p.starts_with(r"\\"))
            .ok_or_else(|| io::Error::other("install from a local Unicode path without %"))?;
        Ok(path.into())
    }

    fn existing(&self) -> io::Result<Option<IRegisteredTask>> {
        let conflict = || {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "logon task belongs to a different installation or was modified; refusing to manage it",
            )
        };
        // SAFETY: the scheduler owns the interfaces. Each out parameter is a
        // fresh local; check every HRESULT before consuming its value.
        unsafe {
            let task = match self.root.GetTask(&self.name) {
                Ok(task) => task,
                Err(e) if e.code() == windows::core::HRESULT::from_win32(2) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let definition = task.Definition()?;
            let mut source = BSTR::new();
            definition.RegistrationInfo()?.Source(&mut source)?;
            let actions = definition.Actions()?;
            let mut count = 0;
            actions.Count(&mut count)?;
            if source != BSTR::from(SOURCE) || count != 1 {
                return Err(conflict());
            }
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let mut path = BSTR::new();
            let mut args = BSTR::new();
            action.Path(&mut path)?;
            action.Arguments(&mut args)?;
            if path != self.path()? || args != self.arguments {
                return Err(conflict());
            }
            Ok(Some(task))
        }
    }

    pub fn registration(&self) -> io::Result<Option<Registration<'_>>> {
        self.existing()?
            .map(|task| {
                Ok(Registration {
                    _owner: self,
                    enabled: unsafe { task.Enabled()? }.as_bool(),
                    allow_ssh: self.read_config()?,
                    task,
                })
            })
            .transpose()
    }

    pub fn install(&self, allow_ssh: bool, enabled: bool) -> io::Result<()> {
        if !self.launcher.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "place reconsole-login.exe next to reconsole.exe before installing",
            ));
        }
        let flags = if self.existing()?.is_some() {
            TASK_UPDATE
        } else {
            TASK_CREATE
        };
        // Use the caller's interactive token for both trigger and principal.
        // No shell, environment expansion, stored password, or elevation.
        unsafe {
            let definition = self.scheduler.NewTask(0)?;
            let info = definition.RegistrationInfo()?;
            info.SetSource(&BSTR::from(SOURCE))?;
            info.SetDescription(&BSTR::from("ReConsole user session manager at sign-in"))?;
            let principal = definition.Principal()?;
            principal.SetUserId(&self.user)?;
            principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
            principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;
            let trigger: ILogonTrigger =
                definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?.cast()?;
            trigger.SetUserId(&self.user)?;
            let settings = definition.Settings()?;
            settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
            action.SetPath(&self.path()?)?;
            action.SetArguments(&self.arguments)?;
            self.save_config(allow_ssh)?;
            let empty = VARIANT::default();
            self.root.RegisterTaskDefinition(
                &self.name,
                &definition,
                flags.0 | if enabled { 0 } else { TASK_DISABLE.0 },
                &empty,
                &empty,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &empty,
            )?;
        }
        Ok(())
    }

    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        let task = self
            .existing()?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "service is not installed"))?;
        if enabled {
            self.read_config()?;
        }
        unsafe { task.SetEnabled(if enabled { VARIANT_TRUE } else { VARIANT_FALSE })? };
        Ok(())
    }

    pub fn running(&self) -> io::Result<bool> {
        match self.existing()? {
            Some(task) => Ok(unsafe { task.State()? } == TASK_STATE_RUNNING),
            None => Ok(false),
        }
    }

    pub fn uninstall(&self) -> io::Result<()> {
        if self.existing()?.is_some() {
            unsafe { self.root.DeleteTask(&self.name, 0)? };
        }
        Ok(())
    }
}

impl Registration<'_> {
    pub fn running(&self) -> io::Result<bool> {
        Ok(unsafe { self.task.State()? } == TASK_STATE_RUNNING)
    }

    pub fn start(&self) -> io::Result<()> {
        unsafe { self.task.Run(&VARIANT::default())? };
        Ok(())
    }
}
