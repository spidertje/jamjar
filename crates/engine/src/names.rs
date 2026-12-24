//! Player-name policy. Names arrive from untrusted clients and are used
//! for filesystem paths (stem directories) AND the wire, so they must be
//! safe for both: short, ASCII, no separators — a name can never traverse
//! out of the session directory.

pub const MAX_NAME_LEN: usize = 32;

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_names() {
        assert!(valid_name("alice"));
        assert!(valid_name("Filip-2"));
        assert!(valid_name("daw_user"));
        assert!(valid_name("a"));
    }

    #[test]
    fn rejects_traversal_and_separators() {
        assert!(!valid_name("../etc"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("a\\b"));
        assert!(!valid_name("dir\nevil"));
        assert!(!valid_name("."));
        assert!(!valid_name(".."));
        assert!(!valid_name("~root"));
    }

    #[test]
    fn rejects_empty_overlong_and_non_ascii() {
        assert!(!valid_name(""));
        assert!(!valid_name(&"x".repeat(MAX_NAME_LEN + 1)));
        assert!(!valid_name("ünicode"));
        assert!(!valid_name("emoji😀"));
        assert!(!valid_name("space name"));
    }
}
