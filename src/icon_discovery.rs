//! Bounded discovery of favicon URLs declared by one HTML page.
//!
//! Only `<head><link rel="icon">` declarations are considered. The first
//! usable `<base href>` supplies the resolution base; otherwise the page URL
//! does. Candidates must be absolute HTTP(S) URLs without credentials, and
//! duplicates that differ only by request fragment are collapsed. At most
//! [`MAX_CANDIDATES`] eligible URLs are returned in declaration order.

use std::collections::HashSet;

use scraper::{Html, Selector};
use url::Url;

/// Largest HTML document accepted for parsing.
pub const MAX_HTML_BYTES: u64 = 256 * 1024;
/// Largest number of declared icon URLs returned for one page.
pub const MAX_CANDIDATES: usize = 2;
/// Largest accepted URL length, matching the catalog limit.
const MAX_URL_BYTES: usize = crate::catalog::MAX_URL_BYTES;

/// Distinct eligible icon URLs declared in the page head, in declaration order.
pub fn declared_icon_urls(html: &[u8], page_url: &str) -> Vec<String> {
    let Ok(page) = Url::parse(page_url) else {
        return Vec::new();
    };
    if !usable_http_url(&page) {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(html);
    let document = Html::parse_document(&text);
    let base = document_base(&document, &page);
    let Ok(links) = Selector::parse("head link[href]") else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for link in document.select(&links) {
        let Some(rel) = link.value().attr("rel") else {
            continue;
        };
        if !rel
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("icon"))
        {
            continue;
        }
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let Some(url) = eligible_candidate(href, &base) else {
            continue;
        };
        if seen.insert(url.clone()) {
            candidates.push(url);
            if candidates.len() == MAX_CANDIDATES {
                break;
            }
        }
    }
    candidates
}

/// First usable `<base href>`; the page URL when the base is absent or refused.
fn document_base(document: &Html, page: &Url) -> Url {
    let Ok(bases) = Selector::parse("head base[href]") else {
        return page.clone();
    };
    let Some(element) = document.select(&bases).next() else {
        return page.clone();
    };
    let Some(href) = element.value().attr("href") else {
        return page.clone();
    };
    match page.join(href.trim()) {
        Ok(resolved) if usable_http_url(&resolved) => resolved,
        _ => page.clone(),
    }
}

/// Resolves one link destination and refuses anything the transport cannot use.
fn eligible_candidate(href: &str, base: &Url) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let mut resolved = base.join(href).ok()?;
    if !usable_http_url(&resolved) {
        return None;
    }
    resolved.set_fragment(None);
    let url = resolved.to_string();
    (url.len() <= MAX_URL_BYTES).then_some(url)
}

fn usable_http_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0)
        && url.as_str().len() <= MAX_URL_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(head: &str) -> Vec<u8> {
        format!("<!doctype html><html><head>{head}</head><body></body></html>").into_bytes()
    }

    #[test]
    fn resolves_relative_links_against_the_document_base_in_declaration_order() {
        let page = "https://example.com/news/index.html?q=1#top";
        let document = html(
            r#"<base href="https://cdn.example.com/assets/">
               <link rel="icon" href="favicon.png">
               <link rel="shortcut icon" href="/second.ico">
               <link rel="stylesheet" href="style.css">"#,
        );

        assert_eq!(
            declared_icon_urls(&document, page),
            vec![
                "https://cdn.example.com/assets/favicon.png".to_string(),
                "https://cdn.example.com/second.ico".to_string(),
            ],
        );
    }

    #[test]
    fn falls_back_to_the_page_url_when_the_base_is_missing_or_unusable() {
        let page = "https://example.com/a/index.html";
        let relative = html(r#"<link rel="icon" href="icon.png">"#);
        assert_eq!(
            declared_icon_urls(&relative, page),
            vec!["https://example.com/a/icon.png".to_string()],
        );

        for bad_base in [
            "javascript:alert(1)",
            "file:///tmp/",
            "https://user:pass@example.com/",
            "https://example.com:0/",
            "not a url",
        ] {
            let document = html(&format!(
                r#"<base href="{bad_base}"><link rel="icon" href="icon.png">"#,
            ));
            assert_eq!(
                declared_icon_urls(&document, page),
                vec!["https://example.com/a/icon.png".to_string()],
                "base: {bad_base}",
            );
        }
    }

    #[test]
    fn only_the_first_usable_base_element_applies() {
        let page = "https://example.com/index.html";
        let document = html(
            r#"<base href="https://one.example.com/">
               <base href="https://two.example.com/">
               <link rel="icon" href="icon.png">"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec!["https://one.example.com/icon.png".to_string()],
        );
    }

    #[test]
    fn icon_relation_is_a_case_insensitive_token() {
        let page = "https://example.com/";
        let document = html(
            r#"<link rel="ICON" href="/a.png">
               <link rel="shortcut Icon" href="/b.png">
               <link rel="apple-touch-icon" href="/c.png">
               <link rel="mask-icon" href="/d.svg">
               <link rel="iconic" href="/e.png">
               <link rel="icon" href="/f.png">"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec![
                "https://example.com/a.png".to_string(),
                "https://example.com/b.png".to_string(),
            ],
        );
    }

    #[test]
    fn links_outside_the_head_and_non_http_destinations_are_ignored() {
        let page = "https://example.com/";
        let mut document = Vec::new();
        document.extend_from_slice(
            br#"<html><head>
                 <link rel="icon" href="javascript:alert(1)">
                 <link rel="icon" href="data:image/png;base64,AAAA">
                 <link rel="icon" href="/ok.png">
                 <link rel="icon" href="">
                 <link rel="icon">
               </head><body>
                 <link rel="icon" href="/body.png">
               </body></html>"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec!["https://example.com/ok.png".to_string()],
        );
    }

    #[test]
    fn candidates_are_deduplicated_by_request_url_and_capped_at_two() {
        let page = "https://example.com/";
        let document = html(
            r#"<link rel="icon" href="/a.png#one">
               <link rel="icon" href="/a.png#two">
               <link rel="icon" href="/a.png">
               <link rel="icon" href="/b.png?v=2">
               <link rel="icon" href="/c.png">
               <link rel="icon" href="/d.png">"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec![
                "https://example.com/a.png".to_string(),
                "https://example.com/b.png?v=2".to_string(),
            ],
        );
    }

    #[test]
    fn credentialed_and_portless_candidates_are_skipped() {
        let page = "https://example.com/";
        let document = html(
            r#"<link rel="icon" href="https://user:pass@example.com/a.png">
               <link rel="icon" href="https://example.com:0/b.png">
               <link rel="icon" href="https://cdn.example.com/c.png">
               <link rel="icon" href="ftp://example.com/d.png">"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec!["https://cdn.example.com/c.png".to_string()],
        );
    }

    #[test]
    fn accepts_plain_http_and_relative_protocol_forms() {
        let page = "https://example.com/a/index.html";
        let document = html(
            r#"<link rel="icon" href="//cdn.example.com/icon.png">
               <link rel="icon" href="http://example.com/fallback.ico">
               <link rel="icon" href="icon.png">"#,
        );
        assert_eq!(
            declared_icon_urls(&document, page),
            vec![
                "https://cdn.example.com/icon.png".to_string(),
                "http://example.com/fallback.ico".to_string(),
            ],
        );
    }

    #[test]
    fn malformed_pages_and_invalid_page_urls_produce_no_candidates() {
        assert!(declared_icon_urls(b"", "not a url").is_empty());
        assert!(declared_icon_urls(b"<html><head>", "https://example.com/").is_empty());
    }

    #[test]
    fn declared_html_limit_matches_the_transport_budget() {
        assert_eq!(MAX_HTML_BYTES, 256 * 1024);
        assert_eq!(MAX_CANDIDATES, 2);
    }
}
