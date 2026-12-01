//! Every check, once, over a whole project.
//!
//! The build, the language server, the docs tests and the studio used to
//! carry their own copy of this list, and the copies disagreed: the editor
//! never ran the `env`, script, output-mode or config checks the build
//! refused. [`check_project`] is the one list. Every stage runs whatever the
//! one before it found — a type error does not hide an accessibility
//! warning — and the findings come back coded, de-duplicated and in order.

use crate::base::vfs::{FsVfs, Vfs};
use crate::diagnostics::{Diagnostic, dedupe};
use crate::project::config::ProjectConfig;
use crate::project::config::project::OutputType;
use crate::project::project_js::Script;
use crate::syntax::parser::ast::{Declaration, Program};
use std::path::Path;

/// The stack each check's thread is given. A thread's default (2 MB) is
/// less than the checker needs to walk a program nested as deeply as the
/// parser allows ([`crate::syntax::parser::MAX_NESTING`]) in a debug build; the
/// memory is only reserved, and touched as deep as a program goes.
#[cfg(not(target_arch = "wasm32"))]
const CHECK_STACK: usize = 16 * 1024 * 1024;

/// Run one check on a thread of its own, with [`CHECK_STACK`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn deep<'scope, T: Send + 'scope>(
    s: &'scope std::thread::Scope<'scope, '_>,
    body: impl FnOnce() -> T + Send + 'scope,
) -> std::thread::ScopedJoinHandle<'scope, T> {
    std::thread::Builder::new()
        .stack_size(CHECK_STACK)
        .spawn_scoped(s, body)
        .expect("a thread for the checks")
}

/// Without threads, the check runs here and now.
#[cfg(target_arch = "wasm32")]
pub(crate) fn deep<T>(
    s: &crate::base::platform::Scope,
    body: impl FnOnce() -> T,
) -> crate::base::platform::Ran<T> {
    s.spawn(body)
}

/// What the checks read.
pub struct Project<'a> {
    /// The program as parsed, before lowering: every file that parsed.
    pub program: &'a Program,
    /// The label each declaration's findings carry — its file's path for
    /// the build, whatever routes it back for an editor.
    pub file_of: &'a dyn Fn(usize) -> String,
    /// The text of each declaration's file, which places a finding at the
    /// expression it names rather than its statement.
    pub source_of: &'a dyn Fn(usize) -> Option<String>,
    /// The project directory, for the checks that read files: `env`, the
    /// scripts' addresses, the config's unknown keys.
    pub dir: Option<&'a Path>,
    pub config: Option<&'a ProjectConfig>,
    /// The file of each declaration, as the project names it.
    pub declaration_files: &'a [String],
    /// The project's own scripts.
    pub scripts: &'a [Script],
    /// The project's own stylesheets, bundled: a flag one of them styles
    /// is a real one.
    pub stylesheets: &'a str,
    /// Whether some file did not parse. Findings that a declaration it
    /// would have held could answer — a name or a component nothing
    /// declares — are left out, so one broken file does not bury the
    /// project in consequences of itself.
    pub incomplete: bool,
}

impl std::fmt::Debug for Project<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Project")
            .field("dir", &self.dir)
            .field("declaration_files", &self.declaration_files)
            .field("incomplete", &self.incomplete)
            .finish_non_exhaustive()
    }
}

/// What came back.
#[derive(Debug)]
pub struct Checked {
    /// Every finding, coded, de-duplicated, in order.
    pub diagnostics: Vec<Diagnostic>,
    /// The program lowered onto the vocabulary the code generators read.
    pub lowered: Program,
    /// What the type checker made of the program as written: every
    /// declared name's type, for an editor's hover and completion, so it
    /// does not check the program a second time.
    pub types: crate::check::sema::types::TypeInfo,
}

/// The codes a missing declaration could explain.
const REFERENCES: &[&str] = &["E101", "E104", "T13", "T06", "R01", "U03", "U04", "U05"];

/// Every check over a project.
pub fn check_project(p: &Project<'_>) -> Checked {
    check_project_via(&FsVfs, p)
}

/// [`check_project`], reading the project's files through `vfs`: an
/// editor's unsaved config, translations and sources are checked as the
/// build reading the same `vfs` would check them.
///
/// # Panics
///
/// When one of the checks, each run on a thread of its own, panics: its
/// panic is passed on.
pub fn check_project_via(vfs: &dyn Vfs, p: &Project<'_>) -> Checked {
    // Each declaration's file and that file's text, asked once here: the
    // checks below run side by side, on threads of their own, and are
    // handed these rather than the caller's closures. An editor runs this
    // each time typing stops; one after another the checks waited for one
    // core, and a busy computer made that core slow.
    let count = p.program.declarations.len();
    let mut labels: Vec<String> = Vec::new();
    let mut texts: Vec<Option<String>> = Vec::new();
    let mut file_ix: Vec<usize> = Vec::with_capacity(count);
    for i in 0..count {
        let file = (p.file_of)(i);
        let at = if let Some(at) = labels.iter().position(|f| *f == file) {
            at
        } else {
            labels.push(file);
            texts.push((p.source_of)(i));
            labels.len() - 1
        };
        file_ix.push(at);
    }
    let file_of = |i: usize| {
        file_ix
            .get(i)
            .and_then(|&at| labels.get(at))
            .cloned()
            .unwrap_or_default()
    };
    let source_of = |i: usize| {
        file_ix
            .get(i)
            .and_then(|&at| texts.get(at))
            .and_then(|t| t.as_deref())
    };
    let file_of: &(dyn Fn(usize) -> String + Sync) = &file_of;
    let shared = Shared {
        program: p.program,
        dir: p.dir,
        config: p.config,
        declaration_files: p.declaration_files,
        scripts: p.scripts,
        stylesheets: p.stylesheets,
    };
    let shared = &shared;
    let site_lang = p.config.map(ProjectConfig::page_lang);
    let env = p.config.map(|c| &c.env);
    let program = p.program;

    // The checks that read the program as parsed, and those that read it
    // lowered, side by side; their findings are joined in the order they
    // were always given, which the de-duplication below keeps.
    let (around, (program_found, types), structure, lowered, from_lowered) =
        crate::base::platform::scope(|s| {
            let around = deep(s, || project_checks_via(vfs, shared, file_of));
            let typed = deep(s, || {
                program_checks_typed(program, file_of, &source_of, env)
            });
            let structure = deep(s, || {
                crate::check::linter::structure::lint_structure(
                    p.program,
                    file_of,
                    site_lang.as_deref(),
                )
            });
            let lowered = crate::check::sema::lower(p.program.clone());
            let from_lowered = lowered_checks(vfs, &lowered, shared, file_of);
            (
                around.join().expect("the project's checks"),
                typed.join().expect("the program's checks"),
                structure.join().expect("the structure's checks"),
                lowered,
                from_lowered,
            )
        });
    let mut out = around;
    out.extend(program_found);
    out.extend(structure);
    out.extend(from_lowered);

    // The text of each file, by the name its findings carry: for the
    // `wf-allow` comments, and the fixes known by their shape.
    let sources: Vec<(String, Option<String>)> =
        labels.iter().cloned().zip(texts.iter().cloned()).collect();
    let text_of = |file: &str| {
        sources
            .iter()
            .find(|(f, _)| f == file)
            .and_then(|(_, s)| s.clone())
    };
    let files: Vec<String> = sources.iter().map(|(f, _)| f.clone()).collect();
    crate::check::allow::apply(&mut out, &files, &text_of);
    for d in out.iter_mut().filter(|d| !d.plans.is_empty()) {
        crate::diagnostics::fixes::realise_with(d, &text_of);
        d.plans.clear();
    }

    if p.incomplete {
        // What a file that did not parse could answer — and an allow the
        // finding it covers may be missing from — is left out.
        out.retain(|d| !REFERENCES.contains(&d.code) && d.code != "U07");
    }
    if let Some(config) = p.config {
        let text = p
            .dir
            .and_then(|dir| vfs.read_to_string(&dir.join(CONFIG)).ok())
            .unwrap_or_default();
        apply_lints(&mut out, &config.lints, &text);
    }
    dedupe(&mut out);
    Checked {
        diagnostics: out,
        lowered,
        types,
    }
}

/// The `test` declarations of the project's `tests/` files, which `wf test`
/// runs and a build never reads: what they place and read is not unused. A
/// file that does not parse is `wf test`'s to report, and is passed over.
fn test_declarations(vfs: &dyn Vfs, dir: &Path) -> Vec<Declaration> {
    let tests = dir.join("tests");
    let Ok(mut files) = vfs.read_dir(&tests) else {
        return Vec::new();
    };
    files.sort();
    files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "wf" || e == "wfx"))
        .filter_map(|f| {
            let source = vfs.read_to_string(f).ok()?;
            crate::syntax::parse_source(&source, &f.to_string_lossy()).ok()
        })
        .flat_map(|program| program.declarations)
        .filter(|d| matches!(d, Declaration::Test(_)))
        .collect()
}

/// What of a [`Project`] the checks share between their threads.
struct Shared<'a> {
    program: &'a Program,
    dir: Option<&'a Path>,
    config: Option<&'a ProjectConfig>,
    declaration_files: &'a [String],
    scripts: &'a [Script],
    stylesheets: &'a str,
}

/// What the project around the program says: its scripts, its assets,
/// what it persists, its config, its env and its translations.
fn project_checks_via(
    vfs: &dyn Vfs,
    p: &Shared<'_>,
    file_of: &(dyn Fn(usize) -> String + Sync),
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let Some(dir) = p.dir else {
        return out;
    };
    out.extend(script_checks_via(vfs, dir, p.scripts));
    out.extend(crate::check::linter::project::missing_assets(
        vfs, p.program, dir, file_of,
    ));
    out.extend(crate::check::linter::project::persist_changes(
        p.program, dir, file_of,
    ));
    if let Some(config) = p.config {
        out.extend(config_checks_via(vfs, dir, config, p.program));
        out.extend(crate::check::linter::lint_env_via(
            vfs,
            dir,
            config,
            p.declaration_files,
        ));
        if let Some(i18n) = &config.i18n
            && let Ok(messages) = crate::project::i18n::load_via(vfs, dir, i18n)
        {
            out.extend(crate::check::linter::project::translations(
                p.program, i18n, &messages, file_of,
            ));
        }
    }
    out
}

/// What the lowered program says: its styles, its accessibility, its
/// contrast, what it declares and never reads, its vocabulary and what its
/// output can hold. Each on a thread of its own; the findings in the order
/// they were always given.
fn lowered_checks(
    vfs: &dyn Vfs,
    lowered: &Program,
    p: &Shared<'_>,
    file_of: &(dyn Fn(usize) -> String + Sync),
) -> Vec<Diagnostic> {
    let theme = p.config.map(|c| c.theme.clone()).unwrap_or_default();
    let published = p
        .config
        .map(|c| c.build.elements.clone())
        .unwrap_or_default();
    let tests = p
        .dir
        .map(|dir| test_declarations(vfs, dir))
        .unwrap_or_default();
    let (accessibility, (contrast, styles), unused, vocabulary, output) =
        crate::base::platform::scope(|s| {
            let accessibility = deep(s, || {
                crate::check::linter::lint_accessibility_in(lowered, file_of)
            });
            let painted = deep(s, || {
                match crate::project::themes::resolve_tokens(lowered, &theme) {
                    Ok(mut tokens) => {
                        let contrast = contrast_of(lowered, &theme, &tokens, file_of);
                        if let Some(config) = p.config {
                            crate::project::themes::apply_motion(&mut tokens, &config.motion);
                        }
                        (
                            contrast,
                            crate::check::linter::styles::lint_styles(
                                lowered,
                                Some(&tokens),
                                file_of,
                            ),
                        )
                    }
                    Err(_) => (
                        Vec::new(),
                        crate::check::linter::styles::lint_styles(lowered, None, file_of),
                    ),
                }
            });
            let unused = deep(s, || {
                crate::check::linter::lint_unused_in(lowered, file_of, &published, &tests)
            });
            let vocabulary = deep(s, || {
                crate::check::linter::lint_vocabulary_with(lowered, p.stylesheets, file_of)
            });
            let output = p.config.map(|config| {
                let mut out = output_checks(lowered, config, file_of);
                if config.build.csp {
                    out.extend(crate::web::codegen::csp::head_violations(
                        p.program,
                        &crate::project::config::project::csp_meta_policy(config),
                        file_of,
                    ));
                }
                out
            });
            (
                accessibility.join().expect("the accessibility checks"),
                painted.join().expect("the style checks"),
                unused.join().expect("the checks for what is unused"),
                vocabulary.join().expect("the vocabulary's checks"),
                output.unwrap_or_default(),
            )
        });
    let mut out = styles;
    let mut lints = accessibility;
    lints.extend(contrast);
    lints.extend(unused);
    out.extend(lints);
    out.extend(vocabulary);
    out.extend(output);
    out
}

/// What a program says about itself, with nothing around it: the
/// structure, the registry's vocabulary and the types. A template rendered
/// with data is held to this.
pub fn program_checks(
    program: &Program,
    file_of: &dyn Fn(usize) -> String,
    source_of: &dyn Fn(usize) -> Option<String>,
) -> Vec<Diagnostic> {
    let texts: Vec<Option<String>> = (0..program.declarations.len()).map(source_of).collect();
    program_checks_typed(
        program,
        file_of,
        &|i| texts.get(i).and_then(|t| t.as_deref()),
        None,
    )
    .0
}

/// [`program_checks`], and the type checker's view of the program, with
/// each declaration's source borrowed.
fn program_checks_typed<'s>(
    program: &Program,
    file_of: &dyn Fn(usize) -> String,
    source_of: &dyn Fn(usize) -> Option<&'s str>,
    env: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
) -> (Vec<Diagnostic>, crate::check::sema::types::TypeInfo) {
    let mut out = crate::check::linter::validate_semantics_in(program, file_of);
    let findings = crate::check::sema::check(program, file_of);
    out.extend(findings.errors);
    out.extend(findings.warnings);
    let typed = crate::check::sema::types::check_sources_with(program, file_of, source_of, env);
    out.extend(typed.findings.errors.iter().cloned());
    out.extend(typed.findings.warnings.iter().cloned());
    out.extend(typed.unresolved.iter().cloned());
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..program.declarations.len() {
        let file = file_of(i);
        if seen.insert(file.clone())
            && let Some(text) = source_of(i)
        {
            out.extend(hidden_directions(&file, text));
        }
    }
    (out, typed)
}

/// E119: a control that turns the direction of what follows it, unseen —
/// the Trojan Source attack (CVE-2021-42574): a comment or a string that
/// draws the code one way while it runs another. Each where it is, by the
/// character's own name.
pub fn hidden_directions(file: &str, text: &str) -> Vec<Diagnostic> {
    let name = |c: char| match c {
        '\u{202A}' => Some("LEFT-TO-RIGHT EMBEDDING"),
        '\u{202B}' => Some("RIGHT-TO-LEFT EMBEDDING"),
        '\u{202C}' => Some("POP DIRECTIONAL FORMATTING"),
        '\u{202D}' => Some("LEFT-TO-RIGHT OVERRIDE"),
        '\u{202E}' => Some("RIGHT-TO-LEFT OVERRIDE"),
        '\u{2066}' => Some("LEFT-TO-RIGHT ISOLATE"),
        '\u{2067}' => Some("RIGHT-TO-LEFT ISOLATE"),
        '\u{2068}' => Some("FIRST STRONG ISOLATE"),
        '\u{2069}' => Some("POP DIRECTIONAL ISOLATE"),
        _ => None,
    };
    let mut out = Vec::new();
    for (l, line) in text.lines().enumerate() {
        for (c_at, c) in line.chars().enumerate() {
            if let Some(n) = name(c) {
                out.push(
                    Diagnostic::coded(
                        "E119",
                        format!("U+{:04X} {n}, unseen, turns the direction of what follows it: the code reads one way and runs another", c as u32),
                        file,
                        l + 1,
                        c_at + 1,
                    )
                    .with_hint("Remove it. Arabic beside Latin needs no control: each run takes its letters' direction"),
                );
            }
        }
    }
    out
}

/// The project's own scripts: a module cannot be linked as a plain
/// script; a file in `public/` at the same address would replace one; a
/// file the scanner could not read is linked, but its names are not in
/// scope.
pub fn script_checks(dir: &Path, scripts: &[Script]) -> Vec<Diagnostic> {
    script_checks_via(&FsVfs, dir, scripts)
}

/// [`script_checks`], looking in `public/` through `vfs`.
pub fn script_checks_via(vfs: &dyn Vfs, dir: &Path, scripts: &[Script]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for script in scripts {
        if let Some((line, col)) = script.scan.module_at {
            out.push(
                Diagnostic::coded(
                    "E110",
                    format!(
                        "`{}` is an ES module, and a script under `src/` is a plain browser script",
                        script.path
                    ),
                    &script.path,
                    line,
                    col,
                )
                .with_hint(
                    "Take off its `import` and `export`: a top-level `function` is global as it is",
                ),
            );
        }
        if vfs.exists(&dir.join("public").join(&script.href)) {
            out.push(
                Diagnostic::coded(
                    "E110",
                    format!(
                        "`{}` and `public/{}` both claim `/{}`",
                        script.path, script.href, script.href
                    ),
                    &script.path,
                    1,
                    1,
                )
                .with_hint(
                    "Keep one of the two: a script under `src/` is written to `js/` in the output",
                ),
            );
        }
        for problem in &script.scan.problems {
            out.push(
                Diagnostic::coded(
                    "E115",
                    format!(
                        "{} — the names it declares are not in scope",
                        problem.message
                    ),
                    &script.path,
                    problem.line,
                    problem.col,
                )
                .with_hint("The file is still linked; the compiler only could not read it"),
            );
        }
    }
    out
}

/// A finding about the config, at the first place `needle` appears in it,
/// the whole of `needle` underlined.
fn config_finding(code: &'static str, message: String, text: &str, needle: &str) -> Diagnostic {
    let place = text.find(needle).and_then(|at| {
        Some((
            crate::diagnostics::line_col(text, at)?,
            crate::diagnostics::line_col(text, at + needle.len())?,
        ))
    });
    match place {
        Some(((line, col), (end_line, end_col))) => {
            Diagnostic::coded(code, message, CONFIG, line, col).with_end(end_line, end_col)
        }
        None => Diagnostic::coded(code, message, CONFIG, 1, 1),
    }
}

/// [`config_finding`] at the first `needle` after `anchor` — a key inside
/// one object, rather than one of the same name elsewhere in the file.
fn config_finding_after(
    code: &'static str,
    message: String,
    text: &str,
    anchor: &str,
    needle: &str,
) -> Diagnostic {
    let start = text.find(anchor).unwrap_or(0);
    let Some(at) = text[start..].find(needle).map(|i| start + i) else {
        return config_finding(code, message, text, anchor);
    };
    match (
        crate::diagnostics::line_col(text, at),
        crate::diagnostics::line_col(text, at + needle.len()),
    ) {
        (Some((line, col)), Some((end_line, end_col))) => {
            Diagnostic::coded(code, message, CONFIG, line, col).with_end(end_line, end_col)
        }
        _ => config_finding(code, message, text, anchor),
    }
}

const CONFIG: &str = "webfluent.app.json";

/// What the configuration asks for that cannot work, or that nothing reads.
pub fn config_checks(dir: &Path, config: &ProjectConfig, program: &Program) -> Vec<Diagnostic> {
    config_checks_via(&FsVfs, dir, config, program)
}

/// [`config_checks`], reading the config through `vfs`.
pub fn config_checks_via(
    vfs: &dyn Vfs,
    dir: &Path,
    config: &ProjectConfig,
    program: &Program,
) -> Vec<Diagnostic> {
    let text = vfs.read_to_string(&dir.join(CONFIG)).unwrap_or_default();
    let mut out = Vec::new();
    for unknown in ProjectConfig::unknown_keys_via(vfs, dir) {
        let key = unknown
            .split('`')
            .nth(1)
            .and_then(|path| path.rsplit('.').next())
            .unwrap_or("");
        let quoted = format!("\"{key}\"");
        let mut d = config_finding("E112", unknown, &text, &quoted);
        // The key, inside its quotes.
        if d.end_column > d.column + 1 {
            d.column += 1;
            d.end_column -= 1;
        }
        out.push(d);
    }

    // A service `wf api` keeps whose files the spec has moved past.
    for (name, message) in crate::project::openapi::files::stale_services(vfs, dir, &config.apis) {
        out.push(config_finding(
            "N07",
            message,
            &text,
            &format!("\"{name}\""),
        ));
    }

    // A theme the config names and the program does not declare stops the
    // build; `wf check` said "No problems" about it.
    let theme_errors = [
        crate::project::themes::resolve::resolve_tokens(program, &config.theme).err(),
        crate::project::themes::resolve::resolve_dark_tokens(program, &config.theme).err(),
    ];
    for e in theme_errors.into_iter().flatten() {
        if let crate::diagnostics::error::WebFluentError::ConfigError(c) = &e {
            out.push(config_finding(
                "E111",
                c.message().to_string(),
                &text,
                "\"theme\"",
            ));
        }
    }

    // A stylesheet, font or script from another origin is code that origin
    // can change after it was read. A hash is how the browser checks it
    // has not; the build cannot work one out without fetching the file.
    for url in config
        .meta
        .fonts
        .iter()
        .chain(config.meta.stylesheets.iter())
        .map(String::as_str)
        .chain(
            config
                .meta
                .scripts
                .iter()
                .map(super::super::project::config::project::ScriptEntry::src),
        )
        .collect::<std::collections::BTreeSet<_>>()
    {
        // A Google Fonts stylesheet is written per user-agent, so its bytes
        // differ between readers and a hash cannot match.
        if !url.contains("://")
            || config.meta.integrity.contains_key(url)
            || url.contains("fonts.googleapis.com")
        {
            continue;
        }
        out.push(
            config_finding(
                "D05",
                format!("`{url}` is loaded from another origin with no integrity hash"),
                &text,
                url,
            )
            .with_hint(
                "Add one to `meta.integrity`, so a change at that origin cannot reach your readers",
            ),
        );
    }

    // A script that waits for the reader's yes waits for ever when nothing
    // asks for it.
    let mut asks = false;
    crate::syntax::node_id::visit_nodes(program, &mut |ui, _, _| {
        asks |= matches!(&ui.component, crate::syntax::parser::ast::ComponentRef::BuiltIn(n) if n == "ConsentBanner");
    });
    if !asks {
        for entry in &config.meta.scripts {
            if entry.loads_on_consent() {
                out.push(
                    config_finding(
                        "D06",
                        format!(
                            "`meta.scripts` loads `{}` once the reader consents, but no `ConsentBanner` asks them",
                            entry.src()
                        ),
                        &text,
                        entry.src(),
                    )
                    .with_hint("Place a `ConsentBanner(\"…\")` in `app`, or drop `\"load\": \"consent\"`"),
                );
            }
        }
    }

    // A module is imported and put on a global; without one to put it on,
    // nothing could reach it.
    for entry in &config.meta.scripts {
        if let crate::project::config::project::ScriptEntry::Spec(spec) = entry
            && spec.module
            && spec.as_name.is_none()
        {
            out.push(
                config_finding(
                    "E111",
                    format!(
                        "`meta.scripts` imports `{}` as a module but names no global for it",
                        spec.src
                    ),
                    &text,
                    &spec.src,
                )
                .with_hint("Add `\"as\": \"Name\"`: its exports are put on `window.Name`"),
            );
        }
    }

    // An `async` script runs whenever it arrives, and one loaded `after`
    // the page once it has painted: a module is imported by the loader
    // rather than linked, so it cannot be either, and `.wf` code could call
    // its globals before they exist.
    for entry in &config.meta.scripts {
        if let crate::project::config::project::ScriptEntry::Spec(spec) = entry
            && spec.load != crate::project::config::project::ScriptLoad::Page
        {
            let (when, setting) =
                if spec.load == crate::project::config::project::ScriptLoad::Consent {
                    ("once the reader consents", "\"load\": \"consent\"")
                } else {
                    ("after the page", "\"load\": \"after\"")
                };
            let problem = if spec.module {
                Some((
                    format!(
                        "`meta.scripts` loads `{}` {when}, but it is a module",
                        spec.src
                    ),
                    format!("A module is imported by the page's loader; drop `{setting}`"),
                ))
            } else if !spec.globals.is_empty() {
                Some((
                    format!(
                        "`meta.scripts` loads `{}` {when}, but `.wf` code calls its globals",
                        spec.src
                    ),
                    format!(
                        "It arrives after the page's code has run: drop `{setting}`, or call it from a project script that waits for it"
                    ),
                ))
            } else {
                None
            };
            if let Some((message, hint)) = problem {
                out.push(config_finding("E111", message, &text, &spec.src).with_hint(hint));
            }
            continue;
        }
        if let crate::project::config::project::ScriptEntry::Spec(spec) = entry
            && spec.is_async
        {
            let problem = if spec.module {
                Some((
                    format!(
                        "`meta.scripts` loads `{}` `async`, but it is a module",
                        spec.src
                    ),
                    "A module is imported by the page's loader; drop `async`",
                ))
            } else if !spec.globals.is_empty() {
                Some((
                    format!(
                        "`meta.scripts` loads `{}` `async`, but `.wf` code calls its globals",
                        spec.src
                    ),
                    "An `async` script may arrive after the page's code runs: drop `async`, or call it from a project script that waits for it",
                ))
            } else {
                None
            };
            if let Some((message, hint)) = problem {
                out.push(config_finding("E111", message, &text, &spec.src).with_hint(hint));
            }
        }
    }

    // A preload is a file on this site, of a kind a preload can name. One
    // from another origin would be refused by the policy the build ships;
    // that origin's font or script is declared in `fonts` or `scripts`.
    for path in &config.meta.preload {
        let elsewhere = path.contains("://") || path.starts_with("//");
        let problem = if elsewhere {
            Some((
                format!("`meta.preload` names `{path}`, on another origin"),
                "Serve the file from this site (`public/`), or declare a font stylesheet in `meta.fonts` and a script in `meta.scripts`",
            ))
        } else if crate::web::codegen::html::preload_kind(path).is_none() {
            Some((
                format!(
                    "`meta.preload` names `{path}`, which is no kind of file a preload can name"
                ),
                "A preload is a font (`woff2`, `woff`, `ttf`, `otf`), a stylesheet, a script or a picture",
            ))
        } else {
            None
        };
        if let Some((message, hint)) = problem {
            out.push(config_finding("E111", message, &text, path).with_hint(hint));
        }
    }

    // A `connect-src` source is an origin, not a path or a keyword: a
    // path is no narrower in a policy than its host, and `'unsafe-…'` has no
    // place in a list of where requests may go.
    for entry in &config.meta.connect {
        if crate::project::config::project::connect_source(entry).is_none() {
            out.push(
                config_finding(
                    "E111",
                    format!("`meta.connect` names `{entry}`, which is not an origin"),
                    &text,
                    entry,
                )
                .with_hint("Write a scheme and a host — `https://api.example.com`, or `https://*.example.com` for its subdomains — or an app's own scheme alone: `ipc:`"),
            );
        }
    }

    // An `img-src` source is likewise an origin, and one a picture can be
    // fetched from.
    for entry in &config.meta.img {
        if crate::project::config::project::img_origin(entry).is_none() {
            out.push(
                config_finding(
                    "E111",
                    format!("`meta.img` names `{entry}`, which is not an origin images load from"),
                    &text,
                    entry,
                )
                .with_hint("Write `https://` and a host — `https://images.example.com`, or `https://*.example.com` for its subdomains"),
            );
        }
    }

    // A `frame-src` source is an origin a page can be framed from.
    for entry in &config.meta.frame {
        if crate::project::config::project::frame_source(entry).is_none() {
            out.push(
                config_finding(
                    "E111",
                    format!(
                        "`meta.frame` names `{entry}`, which is not an origin a frame loads from"
                    ),
                    &text,
                    entry,
                )
                .with_hint("Write `https://` and a host — `https://www.youtube-nocookie.com` — or an app's own scheme alone: `wfpreview:`"),
            );
        }
    }

    // The owner node's identity, and what other settings write into it,
    // come from those settings; `owner_details` only adds to it.
    for key in config.meta.owner_details.keys() {
        let from = match key.as_str() {
            "@type" => Some("`meta.owner`"),
            "@id" | "url" => Some("`meta.site_url`"),
            "name" => Some("`meta.site_name`"),
            "jobTitle" => Some("`meta.job_title`"),
            "sameAs" => Some("`meta.same_as`"),
            "@context" => Some("the page's structured data"),
            _ => None,
        };
        if let Some(from) = from {
            out.push(
                config_finding_after(
                    "E111",
                    format!("`meta.owner_details` sets `{key}`, which comes from {from}"),
                    &text,
                    "\"owner_details\"",
                    &format!("\"{key}\""),
                )
                .with_hint(format!("Remove it here and set {from}")),
            );
        }
    }

    if config.build.output_type == OutputType::Elements {
        for problem in crate::web::codegen::elements::check(program, config) {
            out.push(config_finding("E111", problem, &text, "\"elements\""));
        }
    }

    if let Some(offline) = &config.offline {
        let mut problem = |message: String| {
            out.push(config_finding("E111", message, &text, "\"offline\""));
        };
        if !matches!(config.build.output_type, OutputType::Spa) {
            problem("`offline` is for a web build; this one writes a document".to_string());
        }
        for (path, strategy) in &offline.cache {
            if !crate::project::config::OFFLINE_STRATEGIES.contains(&strategy.as_str()) {
                problem(format!(
                    "`offline.cache` asks for `{strategy}` on `{path}`; the policies are {}",
                    crate::project::config::OFFLINE_STRATEGIES
                        .iter()
                        .map(|s| format!("`{s}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if let Some(fallback) = &offline.fallback {
            let known = program
                .declarations
                .iter()
                .any(|d| matches!(d, Declaration::Page(p) if &p.path == fallback));
            if !known {
                problem(format!(
                    "`offline.fallback` is `{fallback}`, which no page's `path` is; \
                     declare `page Offline(path: \"{fallback}\")` or name a page that exists"
                ));
            }
        }
    }
    out
}

/// What the output this build writes cannot draw: a PDF or a deck has no
/// buttons, handlers or routes.
pub fn output_checks(
    lowered: &Program,
    config: &ProjectConfig,
    file_of: &dyn Fn(usize) -> String,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    match config.build.output_type {
        OutputType::Pdf => {
            for e in crate::check::linter::validate_for_pdf(lowered) {
                out.push(Diagnostic::coded(
                    "E109",
                    format!(
                        "`{}` cannot be drawn in a PDF ({}): {}",
                        e.component, e.context, e.reason
                    ),
                    file_of(e.decl),
                    e.span.line.max(1) as usize,
                    e.span.col.max(1) as usize,
                ));
            }
        }
        OutputType::Slides => {
            for e in crate::check::linter::validate_for_slides(lowered) {
                out.push(Diagnostic::coded(
                    "E109",
                    format!("`{}` in {}: {}", e.component, e.context, e.reason),
                    file_of(e.decl),
                    e.span.line.max(1) as usize,
                    e.span.col.max(1) as usize,
                ));
            }
        }
        // A page draws a chart or a QR code when it is built: what it reads
        // must be known then.
        _ => {
            // What the build can work out, worked out only once a chart or
            // a QR code needs it: most pages have neither.
            let worked_out = std::cell::OnceCell::new();
            let scope = || {
                worked_out.get_or_init(|| {
                    crate::project::static_eval::Scope::from_program_with_env(
                        lowered,
                        &[],
                        &config.env,
                    )
                })
            };
            for (decl, span, name, arg) in unknown_graphic_args(lowered, &scope) {
                out.push(
                    Diagnostic::coded(
                        "E109",
                        format!("`{name}` on a page is drawn when the page is built, and `{arg}` reads a value known only in the browser"),
                        file_of(decl),
                        span.line.max(1) as usize,
                        span.col.max(1) as usize,
                    )
                    .with_hint("Give it a literal, a `const` or a `data` file; a PDF or a template render draws it from any value".to_string()),
                );
            }
        }
    }
    out
}

/// Every `Chart` and `QrCode` argument a build cannot work out: the
/// declaration, the element's place, its name and the argument's.
fn unknown_graphic_args<'s>(
    program: &Program,
    scope: &dyn Fn() -> &'s crate::project::static_eval::Scope,
) -> Vec<(usize, crate::syntax::parser::ast::Span, String, String)> {
    use crate::syntax::parser::{Arg, ComponentRef, Declaration, Statement, StatementKind};
    fn walk<'s>(
        stmts: &[Statement],
        decl: usize,
        scope: &dyn Fn() -> &'s crate::project::static_eval::Scope,
        out: &mut Vec<(usize, crate::syntax::parser::ast::Span, String, String)>,
    ) {
        for stmt in stmts {
            if let StatementKind::UIElement(ui) = &stmt.kind
                && let ComponentRef::BuiltIn(name) = &ui.component
                && (name == "Chart" || name == "QrCode" || name == "Sparkline")
            {
                for arg in &ui.args {
                    let (label, e) = match arg {
                        Arg::Named(k, e) => (k.clone(), e),
                        Arg::Positional(e) => ("value".to_string(), e),
                    };
                    if crate::project::static_eval::eval(e, scope()).is_none() {
                        out.push((decl, ui.span, name.clone(), label));
                        break;
                    }
                }
            }
            if let StatementKind::UIElement(ui) = &stmt.kind {
                walk(&ui.children, decl, scope, out);
                for fill in &ui.slot_fills {
                    walk(&fill.body, decl, scope, out);
                }
            }
            for body in stmt.kind.bodies() {
                walk(body, decl, scope, out);
            }
        }
    }
    let mut out = Vec::new();
    for (i, d) in program.declarations.iter().enumerate() {
        let body: &[Statement] = match d {
            Declaration::Page(p) => &p.body,
            Declaration::Component(c) => &c.body,
            Declaration::App(a) => &a.body,
            _ => continue,
        };
        walk(body, i, scope, &mut out);
    }
    out
}

/// What `lints` says each finding counts as: `"off"` drops it, `"warn"`
/// makes it a warning, `"error"` an error — by its code first, then its
/// family. An error that ships a broken page cannot be lowered, and a
/// setting that asks to is itself refused; so is a key that is no code or
/// family, and a value that is not one of the three.
pub fn apply_lints(
    out: &mut Vec<Diagnostic>,
    lints: &std::collections::BTreeMap<String, String>,
    config_text: &str,
) {
    if lints.is_empty() {
        return;
    }
    let mut problems = Vec::new();
    for (key, value) in lints {
        let known = crate::diagnostics::codes::info(key).is_some()
            || (key.len() == 1
                && crate::diagnostics::codes::CODES
                    .iter()
                    .any(|c| c.code.starts_with(key.as_str())));
        if !known {
            problems.push(config_finding(
                "E111",
                format!("`lints` names `{key}`, which is no code or family"),
                config_text,
                &format!("\"{key}\""),
            ));
        }
        if !matches!(value.as_str(), "off" | "warn" | "error") {
            problems.push(config_finding(
                "E111",
                format!("`lints.{key}` is `{value}`; a finding counts as `off`, `warn` or `error`"),
                config_text,
                &format!("\"{key}\""),
            ));
        }
        if matches!(value.as_str(), "off" | "warn")
            && let Some(info) = crate::diagnostics::codes::info(key)
            && !crate::diagnostics::codes::lowerable(key)
        {
            let _ = info;
            problems.push(
                config_finding(
                    "E111",
                    format!("`lints` lowers `{key}`, an error that ships a broken page; it stays an error"),
                    config_text,
                    &format!("\"{key}\""),
                )
                .with_hint("Fix what it finds; `lints` lowers warnings, and the few errors that cannot break a page"),
            );
        }
    }
    out.retain_mut(|d| {
        let setting = lints
            .get(d.code)
            .or_else(|| lints.get(crate::diagnostics::codes::family(d.code)));
        match setting.map(String::as_str) {
            Some("off") if crate::diagnostics::codes::lowerable(d.code) => false,
            Some("warn") if crate::diagnostics::codes::lowerable(d.code) => {
                d.severity = crate::diagnostics::Severity::Warning;
                true
            }
            Some("error") => {
                d.severity = crate::diagnostics::Severity::Error;
                true
            }
            _ => true,
        }
    });
    out.extend(problems);
}

/// `A13` over each theme the build paints with: the site's own, and the dark
/// one over it.
fn contrast_of(
    program: &Program,
    config: &crate::project::config::project::ThemeConfig,
    tokens: &std::collections::HashMap<String, String>,
    file_of: &dyn Fn(usize) -> String,
) -> Vec<Diagnostic> {
    use crate::project::themes;
    let mut painted = Vec::new();
    if let Ok(Some(light)) = themes::select_theme(program, config) {
        painted.push((light, tokens.clone()));
    }
    if let (Some(name), Ok(Some(dark))) = (
        config.dark.as_deref(),
        themes::resolve_dark_tokens(program, config),
    ) && let Some(decl) = themes::resolve::declared_themes(program)
        .into_iter()
        .find(|t| t.name == name)
    {
        let mut over = tokens.clone();
        over.extend(dark);
        painted.push((decl, over));
    }
    crate::check::linter::lint_contrast_themes(program, &painted, file_of)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(src: &str) -> Vec<Diagnostic> {
        let program = crate::syntax::parse_source(src, "t.wf").unwrap();
        let files = vec!["t.wf".to_string(); program.declarations.len()];
        let source = src.to_string();
        check_project(&Project {
            program: &program,
            file_of: &|_| "t.wf".to_string(),
            source_of: &|_| Some(source.clone()),
            dir: None,
            config: None,
            declaration_files: &files,
            scripts: &[],
            stylesheets: "",
            incomplete: false,
        })
        .diagnostics
    }

    /// What `config_checks` says about this `webfluent.app.json`.
    fn config_findings(json: &str) -> Vec<Diagnostic> {
        let dir = std::env::temp_dir().join(format!(
            "wf-config-check-{}-{}",
            std::process::id(),
            json.len()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CONFIG), json).unwrap();
        let config: ProjectConfig = serde_json::from_str(json).unwrap();
        let program =
            crate::syntax::parse_source("page P(path: \"/\") { Text(\"x\") }", "t.wf").unwrap();
        let out = config_checks(&dir, &config, &program);
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn a_preload_from_another_origin_or_of_no_kind_is_refused() {
        let found = config_findings(
            r#"{"name":"t","meta":{"preload":["https://cdn.example/a.woff2","/notes.txt","/fonts/a.woff2"]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(e111.len(), 2, "{e111:?}");
        assert!(e111[0].contains("another origin"), "{e111:?}");
        assert!(e111[1].contains("/notes.txt"), "{e111:?}");
    }

    #[test]
    fn a_connect_entry_that_is_not_an_origin_is_refused() {
        let found = config_findings(
            r#"{"name":"t","meta":{"connect":["https://*.google-analytics.com","https://api.example.com/v1"]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            e111,
            ["`meta.connect` names `https://api.example.com/v1`, which is not an origin"]
        );
    }

    #[test]
    fn a_script_loaded_after_the_page_may_not_be_a_module_or_have_globals() {
        let found = config_findings(
            r#"{"name":"t","meta":{"scripts":[
                {"src":"https://a.example/a.js","load":"after"},
                {"src":"https://b.example/b.mjs","load":"after","module":true,"as":"B"},
                {"src":"https://c.example/c.js","load":"after","globals":["C"]}]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(e111.len(), 2, "{e111:?}");
        assert!(
            e111[0].contains("b.mjs") && e111[0].contains("module"),
            "{e111:?}"
        );
        assert!(
            e111[1].contains("c.js") && e111[1].contains("globals"),
            "{e111:?}"
        );
        assert!(
            !found.iter().any(|d| d.code == "E112"),
            "`load` is a key the config reads: {found:?}"
        );
    }

    #[test]
    fn a_script_loaded_on_consent_with_no_banner_to_ask_is_d06() {
        let config: ProjectConfig = serde_json::from_str(
            r#"{"name":"t","meta":{"scripts":[{"src":"/count.js","load":"consent"}]}}"#,
        )
        .unwrap();
        let bare =
            crate::syntax::parse_source("page P(path: \"/\") { Text(\"x\") }", "t.wf").unwrap();
        let asked = crate::syntax::parse_source(
            "page P(path: \"/\") { ConsentBanner(\"Count visits?\") }",
            "t.wf",
        )
        .unwrap();
        let dir = std::env::temp_dir();
        let d06 = |program: &Program| {
            config_checks(&dir, &config, program)
                .into_iter()
                .filter(|d| d.code == "D06")
                .count()
        };
        assert_eq!(d06(&bare), 1);
        assert_eq!(d06(&asked), 0);
    }

    #[test]
    fn a_script_loaded_on_consent_may_not_be_a_module_or_have_globals() {
        let found = config_findings(
            r#"{"name":"t","meta":{"scripts":[
                {"src":"https://a.example/a.js","load":"consent"},
                {"src":"https://c.example/c.js","load":"consent","globals":["C"]}]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(e111.len(), 1, "{e111:?}");
        assert!(
            e111[0].contains("c.js") && e111[0].contains("once the reader consents"),
            "{e111:?}"
        );
    }

    #[test]
    fn an_async_script_may_not_be_a_module_or_have_globals() {
        let found = config_findings(
            r#"{"name":"t","meta":{"scripts":[
                {"src":"https://a.example/a.js","async":true},
                {"src":"https://b.example/b.mjs","async":true,"module":true,"as":"B"},
                {"src":"https://c.example/c.js","async":true,"globals":["C"]}]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(e111.len(), 2, "{e111:?}");
        assert!(
            e111[0].contains("b.mjs") && e111[0].contains("module"),
            "{e111:?}"
        );
        assert!(
            e111[1].contains("c.js") && e111[1].contains("globals"),
            "{e111:?}"
        );
    }

    #[test]
    fn an_img_entry_that_is_not_an_origin_is_refused() {
        let found = config_findings(
            r#"{"name":"t","meta":{"img":["https://www.googletagmanager.com","https://cdn.example.com/a.png"]}}"#,
        );
        let e111: Vec<&str> = found
            .iter()
            .filter(|d| d.code == "E111")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            e111,
            [
                "`meta.img` names `https://cdn.example.com/a.png`, which is not an origin images load from"
            ]
        );
    }

    #[test]
    fn owner_details_may_not_set_what_other_settings_do() {
        let json = "{\n  \"name\": \"t\",\n  \"meta\": {\n    \"owner_details\": {\n      \"name\": \"x\",\n      \"email\": \"mailto:a@b.c\"\n    }\n  }\n}";
        let found = config_findings(json);
        let e111: Vec<&Diagnostic> = found.iter().filter(|d| d.code == "E111").collect();
        assert_eq!(e111.len(), 1, "{found:?}");
        assert!(
            e111[0].message.contains("`meta.site_name`"),
            "{}",
            e111[0].message
        );
        assert_eq!(
            e111[0].line, 5,
            "the key inside owner_details, not the project's name"
        );
    }

    #[test]
    fn every_stage_runs_whatever_the_one_before_found() {
        // A type error and an unknown component used to stop the build
        // before the accessibility lint ran; now all three are reported.
        let found = check(
            "page P(path: \"/\", title: \"T\", description: \"D\") {\n    state n: Number = \"x\"\n    Heading(\"T\").h1\n    Buton(\"x\")\n    Image(src: \"/a.png\")\n    Text(\"{n}\")\n}\n",
        );
        let codes: Vec<&str> = found.iter().map(|d| d.code).collect();
        assert!(codes.contains(&"T01"), "{codes:?}");
        assert!(codes.contains(&"E101"), "{codes:?}");
        assert!(codes.contains(&"A01"), "{codes:?}");
        assert!(
            found.iter().all(|d| !d.code.is_empty()),
            "every finding is coded"
        );
    }

    #[test]
    fn an_incomplete_project_leaves_out_what_a_missing_file_could_answer() {
        let program = crate::syntax::parse_source(
            "page P(path: \"/\") { Heading(\"T\").h1  Card2(\"x\") }",
            "t.wf",
        )
        .unwrap();
        let found = check_project(&Project {
            program: &program,
            file_of: &|_| "t.wf".to_string(),
            source_of: &|_| None,
            dir: None,
            config: None,
            declaration_files: &[],
            scripts: &[],
            stylesheets: "",
            incomplete: true,
        })
        .diagnostics;
        assert!(!found.iter().any(|d| d.code == "E101"), "{found:?}");
    }
}
