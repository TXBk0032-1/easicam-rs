//! ink_latency 依赖 Windows 指针输入 API。

#[cfg(windows)]
mod app;
#[cfg(windows)]
#[path = "../synthetic/mod.rs"]
mod synthetic;

#[cfg(windows)]
fn main() {
    app::main();
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("ink_latency 需要在 Windows 上运行");
    std::process::ExitCode::FAILURE
}
