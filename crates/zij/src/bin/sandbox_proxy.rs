fn main() {
    #[cfg(target_os = "linux")]
    {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("zij sandbox proxy: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        match runtime.block_on(zij::run_container_proxy_stdio()) {
            Ok(0) => {}
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("zij sandbox proxy: {error}");
                std::process::exit(1);
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("zij sandbox proxy is only available on Linux");
        std::process::exit(1);
    }
}
