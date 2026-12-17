//! Where the app window may go.
//!
//! The window shows the backend's dashboard and nothing else. A link in a model's answer opens
//! in the user's browser, never inside a window that holds the session token.

/// What to do with a navigation the page asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Navigation {
    /// The backend's own pages: stay in the window.
    Allow,
    /// An ordinary web or mail link: hand it to the system's default program.
    External,
    /// Anything else (`file:`, `javascript:`, custom schemes, nonsense).
    Deny,
}

/// `scheme://host:port` of an absolute http(s) URL, lower-cased, or None.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Userinfo is not part of the origin: `http://127.0.0.1:5@elsewhere/` goes to `elsewhere`.
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase();
    if host_port.is_empty() || host_port.chars().any(|c| c.is_whitespace() || c == '\\') {
        return None;
    }
    let default_port = if scheme == "http" { ":80" } else { ":443" };
    let host_port = host_port.strip_suffix(default_port).unwrap_or(&host_port).to_string();
    Some(format!("{scheme}://{host_port}"))
}

pub fn decide_navigation(target: &str, backend_origin: &str) -> Navigation {
    decide_navigation_with(target, backend_origin, None)
}

/// [`decide_navigation`], where the backend's plugin page origin may load too: the dashboard
/// shows plugin pages in sandboxed frames, and the webview asks about a frame's navigation the
/// same way as about the window's.
pub fn decide_navigation_with(target: &str, backend_origin: &str, page_origin: Option<&str>) -> Navigation {
    let target = target.trim();
    if let Some(origin) = origin_of(target) {
        let page = page_origin.and_then(origin_of);
        return if Some(&origin) == origin_of(backend_origin).as_ref() || Some(&origin) == page.as_ref() {
            Navigation::Allow
        } else {
            Navigation::External
        };
    }
    let scheme = target.split_once(':').map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("mailto") if target.len() > "mailto:".len() => Navigation::External,
        _ => Navigation::Deny,
    }
}

/// Whether `target` is on the backend's host but another port (where plugin pages live).
pub fn same_host_other_port(target: &str, backend_origin: &str) -> bool {
    fn host(origin: &str) -> Option<&str> {
        let authority = origin.split_once("://")?.1;
        let port = authority
            .rsplit_once(':')
            .filter(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        Some(port.map_or(authority, |(h, _)| h))
    }
    match (origin_of(target), origin_of(backend_origin)) {
        (Some(t), Some(b)) => t != b && host(&t) == host(&b),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACKEND: &str = "http://127.0.0.1:43123";

    #[test]
    fn the_backend_stays_and_the_web_goes_to_the_browser() {
        for url in [
            "http://127.0.0.1:43123/",
            "http://127.0.0.1:43123/#token=x",
            "HTTP://127.0.0.1:43123/assets/app.js",
        ] {
            assert_eq!(decide_navigation(url, BACKEND), Navigation::Allow, "{url}");
        }
        for url in [
            "https://example.com/page",
            "http://127.0.0.1:43124/",
            "http://localhost:43123/",
            "http://127.0.0.1:43123@example.com/",
            "mailto:someone@example.com",
        ] {
            assert_eq!(decide_navigation(url, BACKEND), Navigation::External, "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "blob:http://127.0.0.1:43123/x",
            "custom-scheme://x",
            "mailto:",
            "not a url",
            "",
        ] {
            assert_eq!(decide_navigation(url, BACKEND), Navigation::Deny, "{url}");
        }
    }

    #[test]
    fn plugin_pages_load_from_their_own_origin_only() {
        let pages = Some("http://127.0.0.1:43200");
        let page = "http://127.0.0.1:43200/board/dashboard/index.html";
        assert_eq!(decide_navigation_with(page, BACKEND, pages), Navigation::Allow);
        assert_eq!(decide_navigation_with(page, BACKEND, None), Navigation::External);
        assert_eq!(decide_navigation_with("http://127.0.0.1:43201/", BACKEND, pages), Navigation::External);
        assert_eq!(decide_navigation_with("file:///etc/passwd", BACKEND, pages), Navigation::Deny);
    }

    /// A port other than the backend's on the backend's own host: what a plugin page looks like.
    #[test]
    fn other_loopback_ports_are_recognised() {
        assert!(same_host_other_port("http://127.0.0.1:43200/x", BACKEND));
        assert!(!same_host_other_port("http://127.0.0.1:43123/x", BACKEND));
        assert!(!same_host_other_port("https://example.com/", BACKEND));
        assert!(!same_host_other_port("https://a.example/", "https://b.example"));
        assert!(same_host_other_port("http://[::1]:5/", "https://[::1]:6"));
    }

    #[test]
    fn default_ports_name_the_same_origin() {
        assert_eq!(origin_of("https://Example.com:443/x"), Some("https://example.com".into()));
        assert_eq!(origin_of("http://example.com:80"), Some("http://example.com".into()));
        assert_eq!(origin_of("ftp://example.com"), None);
        assert_eq!(origin_of("http:///nohost"), None);
    }
}
