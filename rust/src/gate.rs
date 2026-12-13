//! The browser's way in after the first one (BT-006 FR-12; Issue #240).
//!
//! A page is let in with the token once — in its address, or in the gate's
//! form — and the browser is given a cookie. From then on the cookie lets
//! that browser in: after a reload, in a new tab, after the browser was
//! started again. The token itself stays out of the address, out of the
//! browser's storage and out of the page's reach (`HttpOnly`).
//!
//! What the cookie holds is not the token but a digest of it: another
//! token in the config makes every cookie given before worthless, and the
//! cookie does not say the token to whoever reads the browser's cookie
//! file.
//!
//! A cookie is sent by the browser on its own, also for a request another
//! site's page makes. So it counts only for a request that this server's
//! own page made — or that the user made by opening the address
//! ([`from_own_page`]). `Authorization` and `?token=` are as they were:
//! whoever knows the token is let in from anywhere.
//!
//! One limit that is in the nature of cookies: they belong to a host name,
//! not to a port. Another server on the same host name — something else
//! that listens on this machine — is sent this cookie by the browser when
//! the user opens it there, and could come here with it.

use axum::http::{header, HeaderMap, Method};
use sha2::{Digest, Sha256};

/// How long the browser keeps the cookie: the longest browsers keep one.
const MAX_AGE_SECONDS: u64 = 400 * 24 * 60 * 60;

/// The cookie's name. With the port: a browser keeps one set of cookies
/// for a host name, whatever the port, and two of these servers on one
/// machine must not take each other's.
pub fn cookie_name(port: u16) -> String {
    format!("bt_auth_{port}")
}

/// What the cookie holds for this token.
pub fn cookie_value(token: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"browser-terminal cookie v1\n");
    digest.update(token.as_bytes());
    digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The `Set-Cookie` line that lets this browser in from now on.
pub fn set_cookie(port: u16, token: &str) -> String {
    // Lax: sent when the user follows a link to the page from elsewhere,
    // not with what another site's page asks for by itself.
    format!("{}={}; Path=/; Max-Age={MAX_AGE_SECONDS}; HttpOnly; SameSite=Lax", cookie_name(port), cookie_value(token))
}

/// Whether the request carries the cookie for this token.
pub fn has_cookie(headers: &HeaderMap, port: u16, token: &str) -> bool {
    let (name, value) = (cookie_name(port), cookie_value(token));
    headers.get_all(header::COOKIE).iter().filter_map(|line| line.to_str().ok()).flat_map(|line| line.split(';')).any(|pair| {
        let Some((n, v)) = pair.split_once('=') else { return false };
        n.trim() == name && same(v.trim().as_bytes(), value.as_bytes())
    })
}

/// Equal, in a time that does not say where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Whether the request was made by this server's own page, or by the user
/// opening an address — and not by a page of another site, which the
/// browser would send the cookie along with all the same. `socket`: the
/// request is a WebSocket's.
///
/// - `Origin`, where the browser says it (every WebSocket, every request
///   that is not a plain read): it is this server's — the host and port
///   the request itself names in `Host`.
/// - Without `Origin`: only a read (GET, HEAD), never a WebSocket. Where
///   the browser says where the request comes from (`Sec-Fetch-Site`), it
///   comes from this origin or from the user (an address typed, a
///   bookmark); from another site only as the opening of a page
///   (a link followed), which shows that site nothing.
pub fn from_own_page(method: &Method, headers: &HeaderMap, socket: bool) -> bool {
    if let Some(origin) = text(headers, "origin") {
        let Some(host) = text(headers, "host") else { return false };
        let named = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
        return named.is_some_and(|named| named.eq_ignore_ascii_case(host));
    }
    if socket || !(method == Method::GET || method == Method::HEAD) {
        return false;
    }
    match text(headers, "sec-fetch-site") {
        None | Some("same-origin") | Some("none") => true,
        Some(_) => text(headers, "sec-fetch-mode") == Some("navigate") && text(headers, "sec-fetch-dest") == Some("document"),
    }
}

/// The parameters of the page's address that the gate carries over to the
/// page it opens: everything that was asked for (`session`, `perf`, …)
/// but the token. Encoded again, as a query without the `?`.
pub fn carried(query: Option<&str>) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if name != "token" && name != "next" {
            out.append_pair(&name, &value);
        }
    }
    out.finish()
}

/// The page's address with what the gate carried over.
pub fn page_address(carried_query: &str) -> String {
    let carried = carried(Some(carried_query));
    if carried.is_empty() {
        "/".to_string()
    } else {
        format!("/?{carried}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(lines: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in lines {
            map.append(axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(), value.parse().unwrap());
        }
        map
    }

    #[test]
    fn the_cookie_is_a_digest_of_the_token_and_another_token_makes_it_worthless() {
        let value = cookie_value("s3cret-token");
        assert_eq!(value.len(), 64);
        assert!(value.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!value.contains("s3cret"));
        assert_eq!(value, cookie_value("s3cret-token"));
        assert_ne!(value, cookie_value("s3cret-token2"));

        let line = set_cookie(8000, "s3cret-token");
        assert_eq!(line, format!("bt_auth_8000={value}; Path=/; Max-Age=34560000; HttpOnly; SameSite=Lax"));
        assert!(!line.contains("s3cret"));

        let with = |cookie: &str| headers(&[("cookie", cookie)]);
        assert!(has_cookie(&with(&format!("bt_auth_8000={value}")), 8000, "s3cret-token"));
        assert!(has_cookie(&with(&format!("theme=dark; bt_auth_8000={value} ; x=1")), 8000, "s3cret-token"));
        assert!(has_cookie(&headers(&[("cookie", "a=b"), ("cookie", &format!("bt_auth_8000={value}"))]), 8000, "s3cret-token"));
        // Another token in the config; another server's cookie (its port);
        // the token itself; nothing.
        assert!(!has_cookie(&with(&format!("bt_auth_8000={value}")), 8000, "changed"));
        assert!(!has_cookie(&with(&format!("bt_auth_8001={value}")), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000=s3cret-token"), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000="), 8000, "s3cret-token"));
        assert!(!has_cookie(&with("bt_auth_8000"), 8000, "s3cret-token"));
        assert!(!has_cookie(&HeaderMap::new(), 8000, "s3cret-token"));
    }

    #[test]
    fn the_cookie_counts_for_this_servers_own_page_and_not_for_another_sites() {
        let host = ("host", "127.0.0.1:8000");
        let ok = |method: Method, lines: &[(&str, &str)], socket: bool| {
            let mut all = vec![host];
            all.extend_from_slice(lines);
            from_own_page(&method, &headers(&all), socket)
        };
        // The page's own requests.
        assert!(ok(Method::GET, &[("sec-fetch-site", "same-origin")], false));
        assert!(ok(Method::POST, &[("origin", "http://127.0.0.1:8000"), ("sec-fetch-site", "same-origin")], false));
        assert!(ok(Method::DELETE, &[("origin", "http://127.0.0.1:8000")], false));
        assert!(ok(Method::GET, &[("origin", "http://127.0.0.1:8000")], true));
        assert!(ok(Method::GET, &[("origin", "https://127.0.0.1:8000")], true));
        // The user: an address typed, a bookmark, a reload; a link followed
        // from another site; a browser that says nothing about it.
        assert!(ok(Method::GET, &[("sec-fetch-site", "none"), ("sec-fetch-mode", "navigate")], false));
        assert!(ok(Method::GET, &[("sec-fetch-site", "cross-site"), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")], false));
        assert!(ok(Method::GET, &[], false));

        // Another site's page — also another port of this host.
        for other in ["http://evil.example", "http://127.0.0.1:3000", "http://localhost:8000", "null", "127.0.0.1:8000"] {
            assert!(!ok(Method::GET, &[("origin", other)], true), "{other}");
            assert!(!ok(Method::POST, &[("origin", other)], false), "{other}");
            assert!(!ok(Method::GET, &[("origin", other)], false), "{other}");
        }
        for site in ["cross-site", "same-site"] {
            // An image, a script, a frame of that page.
            assert!(!ok(Method::GET, &[("sec-fetch-site", site), ("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "image")], false));
            assert!(!ok(Method::GET, &[("sec-fetch-site", site), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")], false));
        }
        // What changes something says where it comes from, and a
        // WebSocket does: without that, the cookie is not enough.
        assert!(!ok(Method::POST, &[], false));
        assert!(!ok(Method::PATCH, &[("sec-fetch-site", "same-origin")], false));
        assert!(!ok(Method::GET, &[], true));
        assert!(!from_own_page(&Method::GET, &headers(&[("origin", "http://127.0.0.1:8000")]), true));
    }

    #[test]
    fn the_gate_carries_what_was_asked_for_but_never_the_token() {
        assert_eq!(carried(None), "");
        assert_eq!(carried(Some("")), "");
        assert_eq!(carried(Some("session=abc&perf=1")), "session=abc&perf=1");
        assert_eq!(carried(Some("token=t&session=a%20b&token=u")), "session=a+b");
        assert_eq!(carried(Some("session=%22%3E%3Cscript%3E")), "session=%22%3E%3Cscript%3E");
        assert_eq!(carried(Some("next=x&session=abc")), "session=abc");
        assert_eq!(page_address(""), "/");
        assert_eq!(page_address("token=t"), "/");
        assert_eq!(page_address("session=abc&token=t&perf=1"), "/?session=abc&perf=1");
        // Whatever it holds, it is the page's own address: a path on this server.
        assert!(page_address("//evil.example/&x=http://evil.example").starts_with("/?"));
    }
}
