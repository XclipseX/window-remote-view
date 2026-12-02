//! `rv-host`: CLI / debug entry point. The release app (RemoteView.exe) runs
//! the same engine through `RemoteView.exe --host-worker`.

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some(rv_host_win::input::INPUT_HELPER_FLAG) {
        std::process::exit(rv_host_win::input::run_input_helper());
    }
    std::process::exit(rv_host_win::engine::run_cli(std::env::args().skip(1).collect()));
}
