/// Minimal wildcard matcher: `*` matches any (possibly empty) sequence of characters.
/// Everything else matches literally.
pub fn matches(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn wildcard() {
        assert!(matches("*", ""));
        assert!(matches("*", "app.users"));
        assert!(matches("app.*", "app.users"));
        assert!(matches("app.*", "app.system.profile"));
        assert!(!matches("app.*", "apps.users"));
        assert!(matches("app.user*", "app.users"));
        assert!(matches("*.users", "app.users"));
        assert!(!matches("app.users", "app.users2"));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
    }
}
