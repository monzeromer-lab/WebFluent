//! What a build made, kept by what it was made from (`BuildCache`), so the
//! next build redoes only what an edit changed.
//!
//! A pre-rendered page is the build's costliest output, and an edit to one
//! page changes one page. Each is kept under a key that digests everything
//! its render reads:
//!
//! - the page itself, as the generators read it;
//! - every component it reaches, however it reaches it, transitively;
//! - and what every page reads: the app's shell and the components it
//!   reaches, every store, constant, data file, type, theme and service
//!   (the build-time scope holds them all), every page's header (titles and
//!   routes feed breadcrumbs and structured data), the config, the
//!   translations, and the compiler that rendered it.
//!
//! A declaration is digested through its `Debug` form, so a field added to
//! the syntax tree is in the key without anyone remembering to put it
//! there; and what a page reaches is found the same way — every name the
//! digest saw written as a string — which can only over-count. A cache hit
//! is therefore the page a full build would render, byte for byte; a
//! property test holds the two to that.
//!
//! What a build then makes of each file it writes — the script read back,
//! minified, the file weighed — is kept by the file's text itself, for the
//! build after; what that build does not ask for again is let go.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::{self, Debug, Write as _};
use std::hash::{DefaultHasher, Hasher};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::project::config::ProjectConfig;
use crate::syntax::parser::ast::PageDecl;
use crate::syntax::parser::{Declaration, Program};

/// The compiler, as built: its version and a digest of its sources (the
/// crate's build script), so a cache never outlives the code that made it.
const COMPILER: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("WF_SOURCE_FINGERPRINT")
);

/// The cache a build reads from and adds to. Hand the same one to every
/// build of a project — an editor keeps one for the session — and give it a
/// directory to keep what it holds across runs.
#[derive(Debug, Default)]
pub struct BuildCache {
    dir: Option<PathBuf>,
    pages: Mutex<HashMap<Key, String>>,
    used: Mutex<HashSet<Key>>,
    /// The key each route was last painted under: what a build that
    /// renders only the previewed page writes for every other.
    routes: Mutex<HashMap<String, Key>>,
    /// What builds made of a file's text — read back, minified, weighed —
    /// by that text, so a file an edit did not change is not done again.
    derived: Mutex<Derived>,
    /// The program's build-time scope, by a digest of what it reads.
    scope: Mutex<Option<(Key, crate::project::static_eval::Scope)>>,
    /// Each page's and component's generated code, by [`PageKeys::code`].
    code: crate::web::codegen::js::KeptCode,
}

/// What a build makes of a file's text, which [`BuildCache::derived`] keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Made {
    /// JavaScript read back and found to parse.
    CheckedJs,
    MinifiedJs,
    MinifiedCss,
    /// The length of the text gzipped, in decimal.
    Gzipped,
}

/// The last build's [`Made`] values, and this build's so far: a value the
/// build asks for again moves to `now`, and what it did not ask for is let
/// go when it finishes.
#[derive(Debug, Default)]
struct Derived {
    before: HashMap<Made, HashMap<String, String>>,
    now: HashMap<Made, HashMap<String, String>>,
}

impl BuildCache {
    /// A cache that lasts as long as the value does.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// A cache kept in `dir` as well, so a build after a restart reuses
    /// what the last run made. `wf serve` keeps one in `.wf-cache/build/`.
    pub fn on_disk(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::default()
        }
    }

    /// The page kept under `key`, or `render`'s, kept for next time. The
    /// flag is whether it was kept.
    pub(crate) fn page(
        &self,
        route: &str,
        key: Key,
        render: impl FnOnce() -> String,
    ) -> (String, bool) {
        self.used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        self.routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(route.to_string(), key);
        if let Some(html) = self
            .pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
        {
            return (html.clone(), true);
        }
        if let Some(file) = self.file(key)
            && let Ok(html) = crate::base::outfs::read_to_string(&file)
        {
            self.pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, html.clone());
            return (html, true);
        }
        let html = render();
        if let Some(file) = self.file(key)
            && let Some(dir) = file.parent()
            && crate::base::outfs::create_dir_all(dir).is_ok()
        {
            // Written whole or not at all: a build that stops halfway
            // leaves no half a page for the next to reuse.
            let partial = file.with_extension("partial");
            if crate::base::outfs::write(&partial, &html).is_ok() {
                let _ = crate::base::outfs::rename(&partial, &file);
            }
        }
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, html.clone());
        (html, false)
    }

    /// What `made` makes of `input`, kept from a build before or `make`'s,
    /// kept for the next. `make` answering none (a file that does not
    /// read back) is not kept.
    pub(crate) fn derived(
        &self,
        made: Made,
        input: &str,
        make: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        {
            let mut derived = self
                .derived
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(out) = derived.now.get(&made).and_then(|m| m.get(input)) {
                return Some(out.clone());
            }
            if let Some(out) = derived.before.get_mut(&made).and_then(|m| m.remove(input)) {
                derived
                    .now
                    .entry(made)
                    .or_default()
                    .insert(input.to_string(), out.clone());
                return Some(out);
            }
        }
        // Made without the lock: the weighing runs on every core.
        let out = make()?;
        self.derived
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .now
            .entry(made)
            .or_default()
            .insert(input.to_string(), out.clone());
        Some(out)
    }

    /// What `made` made of `input` in this build or the one before, if
    /// anything.
    pub(crate) fn derived_of(&self, made: Made, input: &str) -> Option<String> {
        self.derived(made, input, || None)
    }

    /// After a build has written everything: let go of what it did not
    /// make or ask for.
    pub(crate) fn finish_derived(&self) {
        let mut derived = self
            .derived
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        derived.before = std::mem::take(&mut derived.now);
        self.code.finish();
    }

    /// The pages' and components' generated code, which the generator
    /// keeps and reads.
    pub(crate) fn kept_code(&self) -> crate::web::codegen::js::KeptCode {
        self.code.clone()
    }

    /// `Scope::for_program(program, env)`, as the build before worked it
    /// out when what it reads — every store and constant, in order, and
    /// `env` — is what it was.
    pub(crate) fn program_scope(
        &self,
        program: &Program,
        env: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> crate::project::static_eval::Scope {
        let mut d = Digest::new();
        d.part(&COMPILER);
        d.part(env);
        for decl in &program.declarations {
            match decl {
                Declaration::Store(store) => d.part(store),
                Declaration::Const(c) => d.part(c),
                _ => {}
            }
        }
        let key = d.key();
        let mut kept = self
            .scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, scope)) = &*kept
            && *at == key
        {
            return scope.clone();
        }
        let scope = crate::project::static_eval::Scope::for_program(program, env);
        *kept = Some((key, scope.clone()));
        scope
    }

    /// Whether a page made from `key` is kept, in memory or on disk.
    pub(crate) fn holds(&self, key: Key) -> bool {
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&key)
            || self.file(key).is_some_and(crate::base::outfs::is_file)
    }

    /// The page `route` was last painted as, in this session, however its
    /// inputs have changed since; kept for the next build as well.
    pub(crate) fn last_paint(&self, route: &str) -> Option<String> {
        let key = *self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(route)?;
        let html = self
            .pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()?;
        self.used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        Some(html)
    }

    /// After a build: let go of what it did not use, in memory and on disk,
    /// so the cache holds the site as it stands and no more.
    pub(crate) fn finish(&self) {
        let used = std::mem::take(
            &mut *self
                .used
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|key, _| used.contains(key));
        self.routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, key| used.contains(key));
        let Some(dir) = &self.dir else {
            return;
        };
        let keep: HashSet<String> = used.iter().map(|k| format!("{}.html", k.hex())).collect();
        if let Ok(entries) = crate::base::outfs::read_dir(dir.join("pages")) {
            for entry in entries {
                let name = entry
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !keep.contains(&name) {
                    let _ = crate::base::outfs::remove_file(&entry);
                }
            }
        }
    }

    fn file(&self, key: Key) -> Option<PathBuf> {
        Some(
            self.dir
                .as_ref()?
                .join("pages")
                .join(format!("{}.html", key.hex())),
        )
    }
}

/// A digest of everything something was made from: 128 bits, two
/// independent hashes of the same bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key(u128);

impl Key {
    pub(crate) fn raw(self) -> u128 {
        self.0
    }

    fn hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// A `fmt::Write` that digests what is written to it, and keeps every
/// string it saw written in quotes — the names a `Debug` form mentions.
///
/// A `Debug` form arrives a few bytes at a time, and a program's runs to
/// megabytes: it is gathered into blocks, each hashed whole and read for
/// its quotes a byte at a time (a quote and a backslash are never part of
/// a longer character).
struct Digest {
    /// Two hashes of the same bytes: `SipHash`, and a multiply-and-shift
    /// over each eight bytes.
    sip: DefaultHasher,
    mix: u64,
    /// The bytes not hashed yet.
    block: Vec<u8>,
    quoted: HashSet<String>,
    in_string: bool,
    escaped: bool,
    current: Vec<u8>,
}

/// How many bytes a [`Digest`] gathers before it hashes them.
const DIGEST_BLOCK: usize = 1 << 16;

impl Digest {
    fn new() -> Self {
        Self {
            sip: DefaultHasher::new(),
            mix: 0xcbf2_9ce4_8422_2325,
            block: Vec::with_capacity(DIGEST_BLOCK),
            quoted: HashSet::new(),
            in_string: false,
            escaped: false,
            current: Vec::new(),
        }
    }

    fn key(&mut self) -> Key {
        self.flush(true);
        Key((u128::from(self.mix) << 64) | u128::from(self.sip.finish()))
    }

    /// Something whole, kept apart from what follows it.
    fn part(&mut self, value: &dyn Debug) {
        let _ = write!(self, "{value:?}");
        let _ = self.write_str("\u{0}");
    }

    /// Hash what is gathered, and read its quotes: every whole block, and
    /// with `all` the rest. A block is always [`DIGEST_BLOCK`] bytes but the
    /// last, so the key is the bytes' and not how they were written.
    fn flush(&mut self, all: bool) {
        let block = std::mem::take(&mut self.block);
        let whole = if all {
            block.len()
        } else {
            block.len() - block.len() % DIGEST_BLOCK
        };
        for chunk in block[..whole].chunks(DIGEST_BLOCK) {
            self.hash(chunk);
        }
        self.block = block;
        self.block.drain(..whole);
    }

    fn hash(&mut self, chunk: &[u8]) {
        self.sip.write(chunk);
        // The length first, so a short last block differs from its padding.
        self.mix = mix(self.mix, chunk.len() as u64);
        let (words, rest) = chunk.as_chunks::<8>();
        for word in words {
            self.mix = mix(self.mix, u64::from_le_bytes(*word));
        }
        let mut last = [0u8; 8];
        last[..rest.len()].copy_from_slice(rest);
        self.mix = mix(self.mix, u64::from_le_bytes(last));
        self.read_quotes(chunk);
    }

    fn read_quotes(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while at < bytes.len() {
            if !self.in_string {
                match bytes[at..].iter().position(|&b| b == b'"') {
                    Some(n) => {
                        self.in_string = true;
                        self.current.clear();
                        at += n + 1;
                    }
                    None => return,
                }
            } else if self.escaped {
                self.current.push(bytes[at]);
                self.escaped = false;
                at += 1;
            } else {
                let Some(n) = bytes[at..].iter().position(|&b| b == b'"' || b == b'\\') else {
                    self.current.extend_from_slice(&bytes[at..]);
                    return;
                };
                self.current.extend_from_slice(&bytes[at..at + n]);
                if bytes[at + n] == b'\\' {
                    self.escaped = true;
                } else {
                    self.in_string = false;
                    let name = String::from_utf8_lossy(&self.current).into_owned();
                    self.quoted.insert(name);
                }
                at += n + 1;
            }
        }
    }
}

/// One step of [`Digest`]'s second hash.
fn mix(state: u64, word: u64) -> u64 {
    let x = (state ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 29)
}

impl fmt::Write for Digest {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.block.extend_from_slice(s.as_bytes());
        if self.block.len() >= DIGEST_BLOCK {
            self.flush(false);
        }
        Ok(())
    }
}

/// A declaration's digest, and the names it mentions.
fn digest(value: &dyn Debug) -> (Key, HashSet<String>) {
    let mut d = Digest::new();
    d.part(value);
    let key = d.key();
    (key, d.quoted)
}

/// The config as a page reads it, in an order that does not change between
/// runs: its settings through JSON (whose objects keep their keys sorted;
/// the config holds hash maps, whose `Debug` order is a run's own), then
/// what the build works out into it and serde skips.
fn canonical_config(config: &ProjectConfig) -> String {
    // Where the site is written is not what a page says: an editor builds
    // each preview into a folder of its own, and its pages are the same.
    let mut config = config.clone();
    config.build.output = String::new();
    let config = &config;
    let settings = serde_json::to_value(config)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let mut sizes: Vec<_> = config.meta.image_sizes.iter().collect();
    sizes.sort();
    format!(
        "{settings}\u{0}{:?}\u{0}{:?}\u{0}{:?}\u{0}{sizes:?}",
        config.build.inline_styles, config.build.frames_itself, config.build.scripts
    )
}

/// A page's header — everything but its body, and no places in its file —
/// which every page reads: titles and routes feed breadcrumbs.
fn header(page: &PageDecl) -> PageDecl {
    PageDecl {
        body: Vec::new(),
        span: crate::base::span::Span::default(),
        header_span: crate::base::span::Span::default(),
        body_span: crate::base::span::Span::default(),
        ..page.clone()
    }
}

/// The keys of a build's pages: worked out once per build from the program
/// its generators read.
pub(crate) struct PageKeys {
    /// What every page reads.
    shared: Key,
    /// Each component's digest and the names it mentions.
    components: HashMap<String, (Key, HashSet<String>)>,
    /// Each page's, likewise.
    pages: HashMap<String, (Key, HashSet<String>)>,
}

impl PageKeys {
    pub(crate) fn new(
        program: &Program,
        config: &ProjectConfig,
        translations: &HashMap<String, HashMap<String, String>>,
        page_sheets: &[&String],
        studio: bool,
    ) -> Self {
        // Each declaration's digest, on every core: what the keys are made
        // of is each one's, in the program's order.
        let digests = super::in_parallel(&program.declarations, &|decl| match decl {
            Declaration::Page(page) => (digest(page), Some(digest(&header(page)).0)),
            other => (digest(other), None),
        });
        let mut keys = Self {
            shared: Key(0),
            components: HashMap::new(),
            pages: HashMap::new(),
        };
        let mut shared = Digest::new();
        shared.part(&COMPILER);
        // A preview's pages carry node ids a site's do not.
        shared.part(&studio);
        shared.part(&canonical_config(config));
        let mut locales: Vec<_> = translations.iter().collect();
        locales.sort_by(|a, b| a.0.cmp(b.0));
        for (locale, messages) in locales {
            let mut messages: Vec<_> = messages.iter().collect();
            messages.sort();
            shared.part(&(locale, messages));
        }
        shared.part(&page_sheets);
        let mut app_names = HashSet::new();
        for (decl, (own, header)) in program.declarations.iter().zip(digests) {
            match decl {
                Declaration::Page(page) => {
                    shared.part(&header);
                    keys.pages.insert(page.name.clone(), own);
                }
                Declaration::Component(c) => {
                    keys.components.insert(c.name.clone(), own);
                }
                Declaration::App(_) => {
                    shared.part(&own.0);
                    app_names = own.1;
                }
                // Stores, constants, data, types, themes, services, scripts,
                // animations and tests: the build-time scope reads them, or
                // the shell does.
                _ => shared.part(&own.0),
            }
        }
        keys.shared = shared.key();
        // The shell is on every page, and so is what it reaches.
        let mut with_shell = Digest::new();
        with_shell.part(&keys.shared);
        for name in keys.reached(&app_names) {
            with_shell.part(&(&name, keys.components[&name].0));
        }
        keys.shared = with_shell.key();
        keys
    }

    /// `page`'s own digest and the names it mentions.
    fn own(&self, page: &PageDecl) -> (Key, HashSet<String>) {
        self.pages
            .get(&page.name)
            .cloned()
            .unwrap_or_else(|| digest(page))
    }

    /// Every component `names` reaches, transitively, in name order.
    fn reached(&self, names: &HashSet<String>) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut queue: Vec<&String> = names.iter().collect();
        while let Some(name) = queue.pop() {
            if let Some((_, mentions)) = self.components.get(name)
                && seen.insert(name.clone())
            {
                queue.extend(mentions.iter());
            }
        }
        seen
    }

    /// The key of a page's or a component's generated code, `name` as a
    /// source map names it (`page:Home`, `component:Row`): it reads what a
    /// paint does, but no route, and what else the generator is told —
    /// `with`. `None` for a name the program does not declare.
    pub(crate) fn code(&self, name: &str, with: &dyn Debug) -> Option<Key> {
        let (own, mentions) = match name.split_once(':')? {
            ("page", page) => self.pages.get(page)?,
            ("component", component) => self.components.get(component)?,
            _ => return None,
        };
        let mut d = Digest::new();
        d.part(&name);
        d.part(&self.shared);
        d.part(own);
        d.part(with);
        for name in self.reached(mentions) {
            d.part(&(&name, self.components[&name].0));
        }
        Some(d.key())
    }

    /// The key of `page` rendered at `route` with `params`.
    pub(crate) fn page(&self, page: &PageDecl, route: &str, params: &dyn Debug) -> Key {
        let (own, mentions) = self.own(page);
        let mut d = Digest::new();
        d.part(&self.shared);
        d.part(&own);
        d.part(&route);
        d.part(params);
        for name in self.reached(&mentions) {
            d.part(&(&name, self.components[&name].0));
        }
        d.key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digested(pieces: &[&str]) -> (Key, HashSet<String>) {
        let mut d = Digest::new();
        for piece in pieces {
            let _ = d.write_str(piece);
        }
        let key = d.key();
        (key, d.quoted)
    }

    /// The key and the names are the bytes', however they were written:
    /// in one piece, a byte at a time, or cut across a block.
    #[test]
    fn a_digest_is_of_the_bytes_and_not_their_pieces() {
        let filler = "x".repeat(DIGEST_BLOCK - 3);
        let text =
            format!("{filler}Name(\"Héro\") Call(\"say \\\"hi\\\"\", \"two\") {filler}\"last\"");
        let whole = digested(&[&text]);
        let bytes: Vec<String> = text.chars().map(String::from).collect();
        let one_by_one = digested(&bytes.iter().map(String::as_str).collect::<Vec<_>>());
        let (a, b) = text.split_at(DIGEST_BLOCK + 2);
        let cut = digested(&[a, b]);
        assert_eq!(whole, one_by_one);
        assert_eq!(whole, cut);
        let want: HashSet<String> = ["Héro", "say \"hi\"", "two", "last"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(whole.1, want);
    }

    /// A byte changed anywhere, or one more, is another key.
    #[test]
    fn a_digest_tells_texts_apart() {
        let base = "a".repeat(DIGEST_BLOCK * 2 + 5);
        let key = digested(&[&base]).0;
        for at in [0, 7, DIGEST_BLOCK - 1, DIGEST_BLOCK, base.len() - 1] {
            let mut changed = base.clone().into_bytes();
            changed[at] = b'b';
            let changed = String::from_utf8(changed).unwrap();
            assert_ne!(digested(&[&changed]).0, key, "a byte at {at}");
        }
        assert_ne!(digested(&[&base, "a"]).0, key, "one more");
        assert_ne!(digested(&[&base, "\u{0}"]).0, key, "a zero more");
        assert_ne!(digested(&[""]).0, digested(&["\u{0}"]).0);
    }
}
