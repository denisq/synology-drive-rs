//! Known server error codes. Most labels come from the `sproto` notes; 0x7000 and 0x8001 were
//! observed live on Drive Server 4.0.4 and differ from those notes.

pub fn describe(code: i64) -> Option<&'static str> {
    Some(match code {
        0x1002 => "wrong user name or password",
        0x1003 => "user account disabled",
        0x1007 => "password expired",
        0x100D => "2-factor code required (--otp)",
        0x100E => "2-factor code invalid",
        0x2002 => "access denied",
        0x3002 => "invalid view id",
        0x3003 => "path not found in this view",
        0x3004 => "name conflict",
        0x3005 => "path too long",
        0x3008 => "disk full",
        0x4001 => "invalid session",
        0x4002 => "session expired",
        0x4003 => "session wiped on the server (connection was unlinked)",
        0x4004 => "client version too low",
        0x7000 => "bad request (unsupported path format or missing parameter)",
        0x7001 => "feature unavailable on this server",
        0x8001 => "no such file or folder",
        _ => return None,
    })
}

/// Errors that mean "log in again".
pub fn is_session_error(code: i64) -> bool {
    matches!(code, 0x4001..=0x4003)
}
