// 未经 tauri CLI 的 release 构建不会启用 tauri/custom-protocol，产物会退化为代理 Vite 开发服务器的 dev 模式。
#[cfg(all(dev, not(debug_assertions)))]
compile_error!(
    "release 构建必须使用 `tauri build`（或 `make build-desktop`），直接 `cargo build --release` 会导致界面无法加载"
);

mod desktop;
#[cfg(not(dev))]
mod frontend;
mod resource_limits;
mod startup;
mod tray;
mod update;

// mimalloc 在释放时主动向操作系统归还内存,避免 glibc 保留页导致
// 关闭窗口后 RSS 无法回落到静默启动水平。
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub fn run() -> std::process::ExitCode {
    if let Some(exit_code) = update::run_replacement_if_requested() {
        return exit_code;
    }
    desktop::run()
}
