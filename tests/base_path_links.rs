//! Links of a site served under a `base_path`: a route takes the path, and an
//! address that isn't the site's own is written as it is.

use std::path::{Path, PathBuf};
use std::process::Command;

const PAGE: &str = r##"
type Source { name: String, url: String }

page Home(path: "/", title: "Home") {
    state rows: [Source] = [
        { name: "Away", url: "https://example.com/a?b=c#d" },
        { name: "Inside", url: "/guide" },
        { name: "Other host", url: "//cdn.example/x" },
        { name: "Write", url: "mailto:a@example.com" },
        { name: "Hostile", url: "javascript:alert(1)" },
    ]
    Link("Literal away", to: "https://example.com/literal")
    Link("Literal inside", to: "/guide")
    Link("Section", to: "#top")
    for r in rows by r.name { Link(r.name, to: r.url) }
    for r in rows by r.name { Link(to: "{r.url}") { Text("{r.name} spliced") } }
    Sidebar {
        Sidebar.Item(to: "https://example.com/side") { Text("Side away") }
        Sidebar.Item(to: "/guide") { Text("Side inside") }
        for r in rows by r.name { Sidebar.Item(to: r.url) { Text("{r.name} side") } }
    }
    Breadcrumb {
        Breadcrumb.Item(to: "https://example.com/crumb") { Text("Crumb away") }
        Breadcrumb.Item(to: "/guide") { Text("Crumb inside") }
    }
}

page Guide(path: "/guide", title: "Guide") { Heading("Guide").h1 }
"##;

fn built(name: &str, base: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("wf-base-links-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("webfluent.app.json"),
        format!(
            r#"{{ "name": "t", "build": {{ "output": "build", "ssg": true, "minify": false, "split": false, "base_path": "{base}" }} }}"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/App.wf"), PAGE).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_wf"))
        .arg("build")
        .current_dir(&dir)
        .output()
        .expect("wf runs");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let html = std::fs::read_to_string(dir.join("build/index.html")).unwrap();
    (dir, html)
}

fn hrefs(html: &str) -> Vec<String> {
    let body = &html[html.find("<body").expect("a body")..];
    regex::Regex::new(r#"<a [^>]*href="([^"]*)""#)
        .unwrap()
        .captures_iter(body)
        .map(|c| c[1].to_string())
        .collect()
}

fn wanted(base: &str) -> Vec<String> {
    let guide = format!("{base}/guide");
    let rows = [
        "https://example.com/a?b=c#d",
        &guide,
        "//cdn.example/x",
        "mailto:a@example.com",
        "",
    ];
    // The link past the navigation comes first, as on every page.
    let mut want = vec!["#wf-main", "https://example.com/literal", &guide, "#top"];
    want.extend(rows);
    want.extend(rows);
    want.extend(["https://example.com/side", &guide]);
    want.extend(rows);
    want.extend(["https://example.com/crumb", &guide]);
    want.into_iter().map(String::from).collect()
}

#[test]
fn only_the_sites_own_links_take_the_base_path_in_the_static_paint() {
    for (name, base) in [("root", ""), ("site", "/site")] {
        let (dir, html) = built(name, base);
        assert_eq!(hrefs(&html), wanted(base), "under {base:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn the_live_page_is_told_which_links_take_the_base_path() {
    let (dir, _) = built("live", "/site");
    let js = app(&dir);
    // Known as it is compiled: an own route takes it, another address does not.
    assert!(js.contains(r#"href: WF._basePath + "/guide""#), "{js}");
    for away in ["literal", "side", "crumb"] {
        let href = format!(r#"href: "https://example.com/{away}""#);
        assert!(js.contains(&href), "no {href} in {js}");
    }
    assert!(js.contains(r##"href: "#top""##), "{js}");
    // Known only as it runs: the runtime decides.
    assert!(js.contains("WF.siteHref("), "{js}");
    let blind = regex::Regex::new(r#"_basePath \+ [^"`\s]"#).unwrap();
    let program = &js[js.rfind("_basePath; },").map_or(0, |at| at + 13)..];
    assert!(!blind.is_match(program), "{program}");
    let _ = std::fs::remove_dir_all(dir);
}

fn app(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("build/app.js")).unwrap()
}

/// Each place a page follows an address holds one from its data to the
/// schemes a browser may follow. A part's `to:` and a player's transcript
/// were written as they came, so `javascript:` ran when they were pressed.
#[test]
fn the_live_page_never_links_to_an_address_a_browser_would_run() {
    let body = r#"
    state rows: [Row] = [{ id: "a", url: "javascript:alert(1)" }]
    derived first = rows.map(r => r.url).join("")
    Link("A link", to: first)
    Sidebar {
        Sidebar.Item(to: first) { Text("Direct") }
        for r in rows by r.id { Sidebar.Item(to: r.url) { Text("Looped") } }
        for r in rows by r.id { Sidebar.Item(to: "{r.url}") { Text("Spliced") } }
    }
    Breadcrumb {
        Breadcrumb.Item(to: first) { Text("Direct") }
        for r in rows by r.id { Breadcrumb.Item(to: r.url) { Text("Looped") } }
    }
    List { List.Item(href: first) { Text("An attribute") } }
    Audio(src: "/a.mp3", transcript: first).controls
    Video(src: "/a.mp4", captions: first).controls
"#;
    let src = format!(
        "type Row {{ id: String, url: String }}\npage P(path: \"/\", title: \"T\", description: \"D\") {{{body}}}\n"
    );
    let followed = regex::Regex::new(r"[{ ](href|src|to): ([^,}]*)").unwrap();
    for (mode, js) in [("spa", crate::common::spa_js(&src)), ("ssg", ssg_js(&src))] {
        let page = &js[js.find("function Page_P(").expect("the page")..];
        let values: Vec<&str> = followed
            .captures_iter(page)
            .map(|c| c.get(2).unwrap().as_str())
            .filter(|v| !v.starts_with('"'))
            .collect();
        assert_eq!(values.len(), 9, "{mode}: {values:?}\n{page}");
        for value in values {
            assert!(value.contains("WF.safeUrl("), "{mode}: {value}\n{page}");
        }
    }
}

fn ssg_js(src: &str) -> String {
    let program = crate::common::parse_program(src).unwrap();
    let mut codegen = webfluent::codegen::JsCodegen::new();
    codegen.set_ssg(true);
    codegen.generate(&program)
}
