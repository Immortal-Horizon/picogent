//! Permission-mode parsing shared by daemon-owned runtime operations.

pub(super) fn client_mode(mode: &str) -> Result<neurust::permission::Mode, String> {
    match mode {
        "terminal" => Ok(neurust::permission::Mode::Prompt),
        "deny" => Ok(neurust::permission::Mode::DenyAll),
        "auto" => Ok(neurust::permission::Mode::AutoAccept),
        "bypass" => Ok(neurust::permission::Mode::Bypass),
        other => Err(format!("unknown daemon client mode `{other}`")),
    }
}

pub(super) fn session_mode(mode: &str) -> Result<neurust::permission::Mode, String> {
    match mode {
        "prompt" => Ok(neurust::permission::Mode::Prompt),
        "auto_accept" => Ok(neurust::permission::Mode::AutoAccept),
        "deny_all" => Ok(neurust::permission::Mode::DenyAll),
        "bypass" => Ok(neurust::permission::Mode::Bypass),
        other => Err(format!("unknown session permission mode `{other}`")),
    }
}
