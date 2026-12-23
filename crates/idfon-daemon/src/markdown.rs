//! `markdown.render`: Markdown to sanitized HTML for the apps' reader
//! (idfon-home `docs/markdown-web.md` §5.4, §6, §9).
//!
//! The output has no raw HTML, no scripts and no front matter. Links and
//! images are absolute (resolved against the page URL) and use allowed
//! schemes only. The apps show it in a web view with JavaScript off and a
//! CSP, so a bug here still cannot run code.

use std::sync::Arc;

use comrak::nodes::{NodeHeading, NodeValue};
use comrak::{Arena, Options};
use idfon_protocol::{ErrorCode, Request, Response};
use url::{Host, Url};

use super::{error_response, request_text, success};

/// Pages larger than this are refused (§5.1 suggests 5 MB).
pub const MAX_BYTES: usize = 5 * 1024 * 1024;

/// Front matter larger than this is ignored (§5.4 suggests 64 KB).
const MAX_FRONT_MATTER: usize = 64 * 1024;

/// `markdown.render { text, base, appearance? }` →
/// `{ html, title, description, prev, next }`.
pub(crate) fn dispatch(request: &Request) -> Response {
    let invalid = |message: &str| {
        error_response(
            request.id.clone(),
            &request.method,
            ErrorCode::InvalidRequest,
            message.into(),
            false,
        )
    };
    let Some(base) = request_text(&request.params, "base").and_then(|base| Url::parse(&base).ok()) else {
        return invalid("base is required (the page's absolute URL)");
    };
    let text = request_text(&request.params, "text").unwrap_or_default();
    if text.len() > MAX_BYTES {
        return invalid("the page is larger than 5 MB");
    }
    let appearance = match request_text(&request.params, "appearance").as_deref() {
        Some("light") => Some(Appearance::Light),
        Some("dark") => Some(Appearance::Dark),
        _ => None,
    };
    let page = render(&text, &base, appearance);
    success(
        request,
        serde_json::json!({
            "html": page.html,
            "title": page.title,
            "description": page.description,
            "prev": page.prev,
            "next": page.next,
        }),
    )
}

/// Light or dark: which of a page's paired images to keep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Appearance {
    Light,
    Dark,
}

impl Appearance {
    /// GitHub's markers (§5.6): an image whose URL ends in the other
    /// appearance's fragment is left out.
    fn hides(self, url: &str) -> bool {
        let other = match self {
            Appearance::Light => "#gh-dark-mode-only",
            Appearance::Dark => "#gh-light-mode-only",
        };
        url.ends_with(other)
    }
}

#[derive(Debug, PartialEq)]
pub struct Rendered {
    /// The page body: sanitized HTML, no `<html>` wrapper.
    pub html: String,
    /// Front-matter `title`, else the first level-1 heading, else the
    /// last part of the URL path (§5.4).
    pub title: String,
    /// Front-matter `description`, if any.
    pub description: Option<String>,
    /// Front-matter `urlPrev` and `urlNext`, absolute, http or https only
    /// (§5.5): the pages before and after this one. The apps fetch them
    /// without asking, so they are on a public host or the page's own (§6).
    pub prev: Option<String>,
    pub next: Option<String>,
}

/// Renders `text` as the page at `base`. Relative links and images resolve
/// against `base`. With an `appearance`, images marked for the other one
/// are left out; without one, both stay.
pub fn render(text: &str, base: &Url, appearance: Option<Appearance>) -> Rendered {
    let mut options = Options::default();
    options.extension.table = true;
    options.extension.strikethrough = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.front_matter_delimiter = Some("---".into());
    // GitHub's anchor rule (§5.4): `#install` scrolls to "Install".
    options.extension.header_id_prefix = Some(String::new());
    // `render.unsafe` stays off: raw HTML becomes a comment, and comrak
    // empties `javascript:`, `vbscript:`, `file:` and `data:` URLs.
    let link_base = base.clone();
    options.extension.link_url_rewriter = Some(Arc::new(move |url: &str| link_url(url, &link_base)));
    let image_base = base.clone();
    options.extension.image_url_rewriter = Some(Arc::new(move |url: &str| image_url(url, &image_base)));

    let arena = Arena::new();
    let root = comrak::parse_document(&arena, text, &options);

    let mut front_matter = None;
    let mut heading = None;
    let mut hidden = Vec::new();
    for node in root.descendants() {
        match &node.data().value {
            NodeValue::FrontMatter(raw) if front_matter.is_none() => front_matter = Some(raw.clone()),
            NodeValue::Heading(NodeHeading { level: 1, .. }) if heading.is_none() => {
                heading = Some(plain_text(node));
            }
            NodeValue::Image(link) if appearance.is_some_and(|a| a.hides(&link.url)) => hidden.push(node),
            _ => {}
        }
    }
    for node in hidden {
        node.detach();
    }
    let fields = front_matter.as_deref().map(front_matter_fields).unwrap_or_default();
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty())
    };
    let title = field("title")
        .or(heading.filter(|heading| !heading.is_empty()))
        .unwrap_or_else(|| last_path_part(base));
    let page_url = |name: &str| {
        field(name)
            .and_then(|url| base.join(&url).ok())
            .filter(|url| matches!(url.scheme(), "https" | "http"))
            .filter(|url| url.host() == base.host() || is_public_host(url))
            .map(String::from)
    };

    let mut html = String::new();
    // Writing into a String cannot fail.
    let _ = comrak::format_html(root, &options, &mut html);
    Rendered {
        html,
        title,
        description: field("description"),
        prev: page_url("urlPrev"),
        next: page_url("urlNext"),
    }
}

/// Whether `url`'s host has a name a public site could have: dotted, not an
/// IP address, and not a name of local networks. By its looks only: a name
/// that resolves to a local address isn't told apart. The apps check again
/// before they fetch, and at each redirect.
fn is_public_host(url: &Url) -> bool {
    const LOCAL: [&str; 9] = [
        "local",
        "localhost",
        "localdomain",
        "internal",
        "intranet",
        "private",
        "home",
        "lan",
        "arpa",
    ];
    let Some(Host::Domain(host)) = url.host() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    let Some((_, last)) = host.rsplit_once('.') else {
        return false;
    };
    let named = last.starts_with("xn--") || (last.len() >= 2 && last.chars().all(|c| c.is_ascii_alphabetic()));
    named && !LOCAL.contains(&last)
}

/// Links: http, https and mailto (§6). A fragment stays relative, so the
/// web view scrolls in place. Anything else is emptied.
fn link_url(url: &str, base: &Url) -> String {
    if url.starts_with('#') {
        return url.to_owned();
    }
    match base.join(url) {
        Ok(resolved) if matches!(resolved.scheme(), "https" | "http" | "mailto") => resolved.into(),
        _ => String::new(),
    }
}

/// Images: https only, or http on an http page (§6: an https page never
/// loads http images). The app's CSP narrows this to the page's origin.
fn image_url(url: &str, base: &Url) -> String {
    match base.join(url) {
        Ok(resolved) if resolved.scheme() == "https" => resolved.into(),
        Ok(resolved) if resolved.scheme() == "http" && base.scheme() == "http" => resolved.into(),
        _ => String::new(),
    }
}

fn plain_text<'a>(node: &'a comrak::nodes::AstNode<'a>) -> String {
    let mut text = String::new();
    for child in node.descendants() {
        match &child.data().value {
            NodeValue::Text(literal) => text.push_str(literal),
            NodeValue::Code(code) => text.push_str(&code.literal),
            NodeValue::SoftBreak | NodeValue::LineBreak => text.push(' '),
            _ => {}
        }
    }
    text.trim().to_owned()
}

/// Top-level `key: value` scalars of the front matter. Only plain and
/// quoted one-line scalars are read; nested values, lists and anchors are
/// skipped, so no YAML feature can expand (§5.4).
fn front_matter_fields(raw: &str) -> Vec<(String, String)> {
    if raw.len() > MAX_FRONT_MATTER {
        return Vec::new();
    }
    raw.lines()
        .filter(|line| !line.starts_with([' ', '\t', '-', '#']) && *line != "---" && *line != "...")
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim();
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return None;
            }
            let value = value.trim();
            if value.starts_with(['&', '*', '|', '>', '[', '{', '!']) {
                return None;
            }
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn last_path_part(base: &Url) -> String {
    base.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()).map(str::to_owned))
        .map(|segment| percent_decode(&segment))
        .unwrap_or_else(|| base.host_str().unwrap_or_default().to_owned())
}

fn percent_decode(text: &str) -> String {
    url::form_urlencoded::parse(format!("x={text}").as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> Rendered {
        page_in(text, None)
    }

    fn page_in(text: &str, appearance: Option<Appearance>) -> Rendered {
        render(
            text,
            &Url::parse("https://idfon.net/files/help/calls.md").unwrap(),
            appearance,
        )
    }

    #[test]
    fn raw_html_and_scripts_never_reach_the_output() {
        let out = page(
            "Hi <b onclick=\"x()\">there</b>\n\n<script>alert(1)</script>\n\n<iframe src=\"https://e.com\"></iframe>\n",
        );
        assert!(!out.html.contains("<b"), "{}", out.html);
        assert!(!out.html.contains("<script"), "{}", out.html);
        assert!(!out.html.contains("<iframe"), "{}", out.html);
        assert!(!out.html.contains("onclick"), "{}", out.html);
        assert!(out.html.contains("there"), "{}", out.html);
    }

    #[test]
    fn links_resolve_against_the_page_and_bad_schemes_are_emptied() {
        let out = page(
            "[next](messages.md) [up](../index.md) [mail](mailto:support@idfon.com) \
             [top](#calls) [js](javascript:alert(1)) [file](file:///etc/passwd) \
             [tel](tel:123) [web](https://idfon.com/terms)\n",
        );
        assert!(
            out.html.contains("href=\"https://idfon.net/files/help/messages.md\""),
            "{}",
            out.html
        );
        assert!(
            out.html.contains("href=\"https://idfon.net/files/index.md\""),
            "{}",
            out.html
        );
        assert!(out.html.contains("href=\"mailto:support@idfon.com\""), "{}", out.html);
        assert!(out.html.contains("href=\"#calls\""), "{}", out.html);
        assert!(out.html.contains("href=\"https://idfon.com/terms\""), "{}", out.html);
        for bad in ["javascript:", "file:", "tel:"] {
            assert!(!out.html.contains(bad), "{bad} in {}", out.html);
        }
    }

    #[test]
    fn images_are_https_only_on_an_https_page() {
        let out = page("![a](shots/calls-light.png) ![b](http://e.com/x.png) ![c](data:image/png;base64,AAAA)\n");
        assert!(
            out.html
                .contains("src=\"https://idfon.net/files/help/shots/calls-light.png\""),
            "{}",
            out.html
        );
        assert!(!out.html.contains("http://e.com"), "{}", out.html);
        assert!(!out.html.contains("data:"), "{}", out.html);
    }

    #[test]
    fn title_comes_from_front_matter_then_heading_then_path() {
        let out = page("---\ntitle: \"Calls and video\"\ndescription: Calling and answering.\ndraft: true\n---\n\n# Calls\n\nText\n");
        assert_eq!(out.title, "Calls and video");
        assert_eq!(out.description.as_deref(), Some("Calling and answering."));
        assert!(!out.html.contains("draft"), "front matter leaked: {}", out.html);

        assert_eq!(page("Intro\n\n# Calls `video`\n").title, "Calls video");
        assert_eq!(page("No heading here.\n").title, "calls.md");
    }

    #[test]
    fn headings_get_github_anchors() {
        let out = page("## Answer a call\n");
        assert!(out.html.contains("id=\"answer-a-call\""), "{}", out.html);
    }

    #[test]
    fn front_matter_ignores_yaml_features() {
        let fields = front_matter_fields("title: &a Big\nalias: *a\nlist:\n  - x\nnested:\n  key: v\nok: 'yes'\n");
        assert_eq!(
            fields,
            vec![
                ("list".into(), "".into()),
                ("nested".into(), "".into()),
                ("ok".into(), "yes".into())
            ]
        );
    }

    #[test]
    fn gfm_tables_and_task_lists_render() {
        let out = page("| a | b |\n| - | - |\n| 1 | 2 |\n\n- [x] done\n");
        assert!(out.html.contains("<table>"), "{}", out.html);
        assert!(out.html.contains("checkbox"), "{}", out.html);
    }

    #[test]
    fn prev_and_next_come_from_front_matter() {
        let out = page("---\nurlPrev: \"add-contacts.md\"\nurlNext: https://idfon.com/x.md\n---\n\nText\n");
        assert_eq!(
            out.prev.as_deref(),
            Some("https://idfon.net/files/help/add-contacts.md")
        );
        assert_eq!(out.next.as_deref(), Some("https://idfon.com/x.md"));

        let out = page("---\nurlPrev: javascript:alert(1)\nurlNext: mailto:a@b.c\n---\n\nText\n");
        assert_eq!((out.prev, out.next), (None, None));
        assert_eq!(page("Text\n").next, None);
    }

    /// The apps fetch these without asking, so a page names no neighbor on
    /// the reader's own network; a page read there keeps its own.
    #[test]
    fn prev_and_next_stay_off_the_local_network() {
        let next = |base: &str, next: &str| {
            let base = Url::parse(base).unwrap();
            render(&format!("---\nurlNext: \"{next}\"\n---\n\nText\n"), &base, None).next
        };
        for host in [
            "192.168.1.1",
            "127.0.0.1",
            "2130706433",
            "[::1]",
            "localhost",
            "router",
            "printer.local",
            "nas.home.arpa",
            "db.internal.",
        ] {
            assert_eq!(
                next("https://idfon.net/a.md", &format!("http://{host}/b.md")),
                None,
                "{host}"
            );
        }
        assert_eq!(
            next("https://idfon.net/a.md", "https://xn--bcher-kva.example/b.md").as_deref(),
            Some("https://xn--bcher-kva.example/b.md")
        );
        assert_eq!(
            next("http://192.168.1.5:8000/a.md", "b.md").as_deref(),
            Some("http://192.168.1.5:8000/b.md")
        );
        assert_eq!(next("http://192.168.1.5:8000/a.md", "http://192.168.1.1/b.md"), None);
    }

    #[test]
    fn appearance_keeps_its_own_images() {
        let text = "![Chats](shots/chats-light.png#gh-light-mode-only)\
                    ![Chats](shots/chats-dark.png#gh-dark-mode-only) ![Plain](shots/x.png)\n";
        let light = page_in(text, Some(Appearance::Light)).html;
        assert!(light.contains("chats-light.png#gh-light-mode-only"), "{light}");
        assert!(!light.contains("chats-dark"), "{light}");
        assert!(light.contains("shots/x.png"), "{light}");

        let dark = page_in(text, Some(Appearance::Dark)).html;
        assert!(dark.contains("chats-dark.png"), "{dark}");
        assert!(!dark.contains("chats-light"), "{dark}");

        let both = page(text).html;
        assert!(both.contains("chats-light") && both.contains("chats-dark"), "{both}");
    }

    /// Any page renders, in time that follows its size.
    #[test]
    fn any_page() {
        let base = Url::parse("https://idfon.net/files/help/calls.md").unwrap();
        let pages = [
            "---\ntitle: \"A page\"\nurlNext: b.md\n---\n# Calls\n\n[b](b.md) ![i](i.png#gh-dark-mode-only) <https://a.b>\n",
            "| a | b |\n| - | :-: |\n| `c` | ~~d~~ |\n\n- [x] one\n  1. two\n\n> quote[^1]\n\n[^1]: note\n",
            "a **b *c* d** `e` &amp; <b>f</b>\n===\n\n```rust\nlet a = 1;\n```\n\n[l]: https://a.b/c \"t\"\n[l]\n",
        ];
        idfon_stress::text("pages", &pages, |text| {
            let page = render(text, &base, Some(Appearance::Light));
            assert!(!page.html.contains("<script") && !page.html.contains("href=\"javascript:"));
            for link in [page.prev, page.next].into_iter().flatten() {
                assert!(Url::parse(&link).is_ok_and(|url| matches!(url.scheme(), "https" | "http")));
            }
        });
        let parts = [
            "> ",
            "- ",
            "[",
            "](",
            "![",
            "*a ",
            "_a",
            "**",
            "`",
            "`a``",
            "~",
            "|a",
            "|a|\n|-|\n",
            "<",
            "<!--",
            "&",
            "[^a]",
            "[^a]: b\n",
            "[a]: b\n",
            "[a]",
            "# ",
            "#a\n",
            "1. a\n",
            "\\",
            "www.a",
            "a@b.c ",
            "http://",
            "\n",
        ];
        // 15 s for all of them, so only when asked.
        if idfon_stress::long().is_some() {
            idfon_stress::large("pages", &parts, |text| {
                render(text, &base, Some(Appearance::Dark));
            });
        }
    }
}
