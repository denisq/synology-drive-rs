//! User-facing NAS paths.
//!
//! The protocol addresses My Drive as `/mydrive/...` and team folders as `/team-folders/<name>/...`.
//! People think in the names the official client and DSM use: your personal space is **home**
//! (its share name) and a team folder is just its name. So sdrive shows and accepts:
//!
//! | you type / see       | protocol                         |
//! |----------------------|----------------------------------|
//! | `home`               | `/mydrive/`                      |
//! | `home/Documents`     | `/mydrive/Documents`             |
//! | `photo/2020`         | `/team-folders/photo/2020`       |
//!
//! A leading `/` is optional. The protocol forms are still accepted (scripts written earlier).

/// User path -> protocol path (`/mydrive/...` or `/team-folders/<name>/...`, no trailing `/`
/// except for the My Drive root `/mydrive/`).
pub fn to_drive(p: &str) -> String {
    let p = p.trim();
    let full = if p.starts_with("/mydrive") || p.starts_with("/team-folders/") {
        p.to_owned()
    } else {
        let t = p.trim_start_matches('/');
        let (share, rest) = t.split_once('/').unwrap_or((t, ""));
        let share = if share.is_empty() { "home" } else { share };
        if share.eq_ignore_ascii_case("home") || share.eq_ignore_ascii_case("my drive") || share == "mydrive" {
            format!("/mydrive/{rest}")
        } else {
            format!("/team-folders/{share}/{rest}")
        }
    };
    let t = full.trim_end_matches('/');
    if t == "/mydrive" {
        "/mydrive/".to_owned()
    } else {
        t.to_owned()
    }
}

/// Protocol path -> what people see.
pub fn display(drive: &str) -> String {
    if let Some(rest) = drive.strip_prefix("/mydrive") {
        let rest = rest.trim_matches('/');
        return if rest.is_empty() {
            "home".into()
        } else {
            format!("home/{rest}")
        };
    }
    if let Some(rest) = drive.strip_prefix("/team-folders/") {
        return rest.trim_end_matches('/').to_owned();
    }
    drive.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_paths_to_protocol() {
        assert_eq!(to_drive("home"), "/mydrive/");
        assert_eq!(to_drive("/home/"), "/mydrive/");
        assert_eq!(to_drive("home/Documents/"), "/mydrive/Documents");
        assert_eq!(to_drive("Home/Books"), "/mydrive/Books");
        assert_eq!(to_drive(""), "/mydrive/");
        assert_eq!(to_drive("photo/2020"), "/team-folders/photo/2020");
        assert_eq!(to_drive("/photo"), "/team-folders/photo");
        // protocol forms still work
        assert_eq!(to_drive("/mydrive"), "/mydrive/");
        assert_eq!(to_drive("/mydrive/Books/"), "/mydrive/Books");
        assert_eq!(to_drive("/team-folders/photo/2020/"), "/team-folders/photo/2020");
    }

    #[test]
    fn protocol_paths_to_display() {
        assert_eq!(display("/mydrive/"), "home");
        assert_eq!(display("/mydrive"), "home");
        assert_eq!(display("/mydrive/sdrive-test"), "home/sdrive-test");
        assert_eq!(display("/team-folders/photo/2020"), "photo/2020");
        assert_eq!(display("/team-folders/photo/"), "photo");
        for p in ["home/a/b", "photo/x", "home"] {
            assert_eq!(display(&to_drive(p)), p, "round trip {p}");
        }
    }
}
