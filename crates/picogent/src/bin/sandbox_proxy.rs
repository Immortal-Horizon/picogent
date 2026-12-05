fn main() {
    #[cfg(target_os = "linux")]
    {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("picogent sandbox proxy: cannot start async runtime: {error}");
                std::process::exit(1);
            }
        };
        match runtime.block_on(picogent::run_container_proxy_stdio()) {
            Ok(code) if code == 0 => {}
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("picogent sandbox proxy: {error}");
                std::process::exit(1);
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("picogent sandbox proxy is only available on Linux");
        std::process::exit(1);
    }
}
