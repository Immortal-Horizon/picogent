use neurust::tool::NetworkDestination;

pub fn validate_destination(destination: &NetworkDestination) -> Result<(), String> {
    let host = destination.host.as_str();
    if host.is_empty()
        || host.len() > 253
        || destination.port == 0
        || host.chars().any(char::is_control)
        || host.chars().any(char::is_whitespace)
        || host.contains(['/', '\\', '@', '#', '?'])
        || (host.contains(':') && parse_ip_host(host).is_none())
    {
        return Err("destination must be a host name or IP address and nonzero port".to_owned());
    }
    Ok(())
}

fn parse_ip_host(host: &str) -> Option<std::net::IpAddr> {
    let unwrapped = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
    unwrapped.parse().ok()
}
