// The persistent launcher uses DETACHED_PROCESS. The same image must also
// be a console-subsystem client when started by ConDrv for a serial session.
#![windows_subsystem = "console"]

fn main() {
    reconsole_tty_windows::run()
}
