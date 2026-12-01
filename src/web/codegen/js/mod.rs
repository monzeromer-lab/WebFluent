use crate::project::builtin::{
    builtin_to_html, element_tag, implicit_role, input_type, is_void, landmark_label,
    layout_arg_classes, modifier_to_class,
};
pub(crate) use crate::registry::browser::is_root_attribute;
pub use crate::registry::browser::{
    BROWSER_GLOBALS, BROWSER_VALUES, DRAG_PROPS, GESTURE_EVENTS, SCALAR_METHODS,
};
use crate::syntax::node_id::NodeMap;
use crate::syntax::parser::ast::{
    ActionDecl, AnimateConfig, ApiDecl, AppDecl, Arg, ArmPattern, BinOp, ComponentDecl,
    ComponentRef, ConnectionDecl, ConnectionKind, Declaration, DerivedDecl, EventHandler, Expr,
    ForStmt, IfStmt, MatchStmt, PageDecl, Program, ResourceDecl, ShowStmt, Span, StateDecl,
    Statement, StatementKind, StoreDecl, StringPart, StyleProperty, TypeDecl, TypeRef, UIElement,
    UnaryOp, ValidateDecl,
};
use crate::web::runtime;
use std::collections::HashMap;

mod body;
mod dom;
mod expr;
mod externals;
mod names;
mod net;
mod patterns;
mod reactive;
mod statement;
mod store;
#[cfg(test)]
mod tests;
mod widgets;

use crate::base::text::{camel_to_kebab, capitalize_first, kebab_case, to_camel_case};
use expr::Cx;
internal! {
    pub use expr::{Holder, LIST_AND_STRING_HELPERS, method_to_js, scalar_method};
}
use externals::BROWSER_CLASSES;
pub use externals::{external_modules, externals_module};
use names::{
    action_lets, action_names, bare, bare_list, body_signals, declared_names, js_component, js_str,
    sig, template_text, top_level,
};
use net::{api_setting, fetch_word, resource_names};
use reactive::{BindTarget, MUTATORS, frame_origin, path_of};
use statement::{StmtCx, emitted, shows_optimistically};
use widgets::{form_options, forms_in, refinement_in, validated_names};

/// What a connection's handle holds as signals.
pub const CONNECTION_SIGNALS: &[&str] = &["state", "error", "pending", "messages", "closure"];
/// What a resource's handle holds as signals.
pub const RESOURCE_SIGNALS: &[&str] = &[
    "state",
    "data",
    "error",
    "refreshing",
    "value",
    "isLoading",
    "isLoaded",
    "isFailed",
    "isRefreshing",
    "pending",
    "items",
    "hasMore",
];

/// What the emitter of a `Menu` and a `Dropdown` reads itself, whichever of
/// the two it draws: never an attribute of the element.
pub const MENU_READS: &[&str] = &[
    "trigger",
    "label",
    "visible",
    "anchor",
    "at",
    "placement",
    "offset",
];

/// What a control drawn in a box — `Switch`, `Checkbox`, `Radio`, `Slider`,
/// `DatePicker`, `FileUpload` — takes on the box rather than on its input:
/// what is the whole control's, its label and its input together. Every
/// other attribute is its input's, where its handlers are.
pub const BOX_ATTRS: &[&str] = &["hidden", "lang", "dir"];

/// The modes a bundle is built in, chosen once before
/// [`JsCodegen::generate`]. Each is off by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches of the generated code"
)]
pub struct JsOptions {
    /// The pages were pre-rendered: the bundle takes each over in place
    /// rather than drawing it.
    pub ssg: bool,
    /// A build for the dev server: responses are held to their declared
    /// types at the network boundary.
    pub dev: bool,
    /// Each page is its own chunk, loaded when its route shows.
    pub split_pages: bool,
    /// Every runtime module ships, for a site whose own scripts reach for
    /// `WF` in ways a build cannot see.
    pub full_runtime: bool,
    /// The service worker `offline` in the config asks for is registered;
    /// `Some(true)` also keeps writes made offline (`sync`).
    pub offline: Option<bool>,
    /// The runtime's own names are shortened (a minified build that is not
    /// the dev server's, which keeps them readable).
    pub mangle: bool,
}

/// What a `match` over `Json` is over in `program`, which only the type
/// checker knows — asked only of a program that names `Json`, or matches
/// one of its cases: a dropped value, a worker's answer and
/// `JSON.parse(…)` are `Json` without the program saying so.
pub fn json_subjects_of(program: &Program) -> Vec<Expr> {
    if program.declarations.iter().any(|d| {
        let text = format!("{d:?}");
        text.contains("\"Json\"")
            || ["string", "number", "object", "array", "bool", "null"]
                .iter()
                .any(|case| text.contains(&format!("Case(\"{case}\"")))
    }) {
        crate::check::sema::types::check(program, &|_| String::new()).json_subjects
    } else {
        Vec::new()
    }
}

/// The code earlier builds generated for pages and components, by a key of
/// everything one's code reads (the build works it out: the page or the
/// component, the components it reaches, the rest of the program but the
/// bodies of the other pages and components, the config). One an edit did
/// not reach is not generated again. What a build used is kept until the
/// build after it, which lets go of what it did not use.
#[derive(Clone, Debug, Default)]
pub struct KeptCode(std::sync::Arc<std::sync::Mutex<KeptGenerations>>);

#[derive(Debug, Default)]
struct KeptGenerations {
    before: HashMap<u128, String>,
    now: HashMap<u128, String>,
}

impl KeptCode {
    fn generations(&self) -> std::sync::MutexGuard<'_, KeptGenerations> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The code kept under `key`, kept on for the next build too.
    fn get(&self, key: u128) -> Option<String> {
        let mut kept = self.generations();
        if let Some(code) = kept.now.get(&key) {
            return Some(code.clone());
        }
        let code = kept.before.remove(&key)?;
        kept.now.insert(key, code.clone());
        Some(code)
    }

    fn keep(&self, key: u128, code: String) {
        self.generations().now.insert(key, code);
    }

    /// A build is over: what it did not use is let go.
    pub fn finish(&self) {
        let mut kept = self.generations();
        kept.before = std::mem::take(&mut kept.now);
    }
}

/// JavaScript code generator — compiles the AST to a JS bundle with reactivity and routing.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches of the generated code"
)]
pub struct JsCodegen {
    output: String,
    /// A page a test, or `wf verify --fakes`, opens: the program's fakes
    /// answer its endpoints, and a call none answers is reported rather
    /// than sent. A build leaves fakes out.
    fakes: bool,
    /// `build.sourcemap`: each declaration's source (by `map_key`) as an
    /// index into the map's sources; the one being emitted; and the marker
    /// the next line written starts with (`codegen::sourcemap`).
    map_files: Option<HashMap<String, usize>>,
    map_file: Option<usize>,
    pending_mark: Option<String>,
    /// A build for `wf serve`: each response a type is declared for carries
    /// that type's shape, which the runtime holds the response to.
    dev: bool,
    /// The program's records and enums, for those shapes, and for what a
    /// type's `decode` holds a value to.
    shapes: (HashMap<String, TypeDecl>, HashMap<String, Vec<String>>),
    /// What each `match` over the language's `Json` is over, as the type
    /// checker finds them: a JSON value is plain at run time, so such a
    /// match reads the value's kind rather than a tag.
    json_subjects: Vec<Expr>,
    /// Each error enum's statuses: the status, the case it goes to, and
    /// the type of the body it carries.
    error_enums: HashMap<String, Vec<(u16, String, TypeRef)>>,
    /// Each endpoint's first parameter, by `Service.endpoint` or
    /// `Service.group.endpoint`: what a value written without a name is.
    endpoint_first: HashMap<String, String>,
    /// Every service and group the program declares (`Backend`,
    /// `Backend.people`): a method called on one is an endpoint, whatever its
    /// name — `Backend.people.remove(id: x)` is never a list's `remove`.
    api_names: std::collections::HashSet<String>,
    /// For each action being written, innermost last, how a `try` in it
    /// passes an error up — `"enum"`, `"http"`, `"same"` — when it declares
    /// a result, and whether that result holds a value.
    action_results: Vec<Option<(&'static str, bool)>>,
    /// `Some(sync)` when the config names `offline`: the service worker is
    /// registered at boot, and `sync` keeps writes made offline.
    offline: Option<bool>,
    /// `meta.scripts` entries loaded `"after"` the page, with their
    /// integrity hashes: asked for by the runtime once the page has painted.
    later: Vec<(String, Option<String>)>,
    /// `meta.scripts` entries loaded only on the reader's consent
    /// (`"load": "consent"`), with their integrity hashes.
    consented: Vec<(String, Option<String>)>,
    /// Ship every runtime module rather than the ones the program reaches
    /// (`build.runtime: "full"`).
    full_runtime: bool,
    /// Shorten the runtime's own names ([`JsOptions::mangle`]).
    mangle: bool,
    /// The runtime modules this build kept, and the bytes they came to, for
    /// `wf build --stats`. Filled by `generate`.
    /// What reaches into the runtime, as the last `generate` saw it: the
    /// report of what it kept is worked out from it when it is asked for.
    runtime_reached: String,
    runtime_modules: std::cell::OnceCell<Vec<&'static str>>,
    runtime_report: std::cell::OnceCell<Vec<runtime::Kept>>,
    runtime_bytes: usize,
    indent: usize,
    /// Track user-defined component names so we can reference them
    components: Vec<String>,
    /// Track store names
    stores: Vec<String>,
    /// Each store's actions that await, as `(store, action)`: a call of one
    /// is work a button waits for.
    store_async_actions: Vec<(String, String)>,
    /// The program's `const` names: plain values, read as written.
    consts: Vec<String>,
    /// The program's constants as build-time values, for what is drawn when
    /// the page is built (a chart, a QR code).
    static_scope: Option<crate::project::static_eval::Scope>,
    /// `env.NAME` values from the project's config, emitted once.
    env: std::collections::BTreeMap<String, serde_json::Value>,
    /// The menu lists being drawn, innermost last: a `Menu.Sub` opens
    /// beside the one it is in.
    menu_lists: Vec<String>,
    /// Every store's connections, as `(store, name)`: `Lang.css.pending`
    /// is a signal on the handle, as a page's own connection's is.
    store_connections: Vec<(String, String)>,
    /// The connections of the store being emitted.
    own_connections: Vec<String>,
    /// Every store's resources, as `(store, name)`: `Feed.rows.state` is a
    /// signal on the handle, as a page's own resource's is.
    store_resources: Vec<(String, String)>,
    /// The resources of the store being emitted.
    own_resources: Vec<String>,
    /// The options of the `VirtualList` whose `for` is drawn next.
    window_opts: Option<Vec<String>>,
    /// Names bound by an enclosing `for` loop, innermost last.
    ///
    /// `WF.each` calls the body with the item as a plain parameter, so a
    /// reference to it must stay plain. Treating it as state instead emitted
    /// `_item()` against a binding named `item` — a `ReferenceError` the moment
    /// a non-empty list rendered.
    loop_bindings: Vec<String>,
    /// The `let`s of the imperative block being emitted, innermost last: a
    /// signal of the block's own, which shadows a prop, a route parameter
    /// or a resource of the same name until the block ends.
    block_lets: Vec<String>,
    /// The positions in `loop_bindings` of the names bound live: a `match`
    /// arm's binding, an `if let`'s and a keyed `for`'s item and index. Each
    /// is handed to its body as an accessor `$name`, and read as `$name()`,
    /// so what reads it is drawn as what reads state is — and follows a
    /// refreshed response, a new payload or a changed row in place. A
    /// program's names cannot hold a `$`, so the accessor never stands in
    /// for a state's `_name`, a component's `_p` or an element's `_e3`.
    live_at: Vec<usize>,
    /// The `for` loops being emitted, innermost last: the item's name, the
    /// list it comes from and whether the loop is keyed — so `bind:
    /// t.title` writes the item and tells the list it changed.
    loop_sources: Vec<(String, Expr, bool)>,
    /// Parameters of the lambdas being emitted, innermost last.
    ///
    /// `items.filter(x => x.done)` binds `x` as a plain JavaScript parameter,
    /// so a reference to it inside the body must stay plain. It used to fall
    /// through to the signal path and become `_x()` — a `ReferenceError` in any
    /// page or component. (`emit_expr` takes `&self`, hence the cell.)
    lambda_params: std::cell::RefCell<Vec<String>>,
    /// Locals declared so far in the store action being emitted, so a second
    /// assignment does not redeclare.
    store_locals: std::cell::RefCell<Vec<String>>,
    /// The shape a `let`'s declared type gives the `http` call it awaits —
    /// `let rows: [Row] = try await http.get(url)` — taken by that call, so
    /// its answer is held to the type as any other request's is.
    answer_shape: std::cell::RefCell<Option<String>>,
    /// i18n: default locale and translations (locale -> key -> value)
    i18n_default_locale: Option<String>,
    i18n_translations: HashMap<String, HashMap<String, String>>,
    /// SSG mode: emit hydration instead of full mount
    ssg_mode: bool,
    /// Base path for deployment (e.g., "/WebFluent")
    base_path: String,
    /// The app's own schemes a frame's address may use.
    app_schemes: Vec<String>,
    /// Each page's title, so the router can set `document.title` when it
    /// shows the page; a SPA otherwise keeps the entry page's title forever.
    page_titles: HashMap<String, String>,
    /// A title that splices more than a parameter's name, compiled to a
    /// function of the route's parameters.
    page_title_fns: HashMap<String, String>,
    /// Each page's own `lang:`, which the router puts on `<html>` when it
    /// shows the page.
    page_langs: HashMap<String, String>,
    /// The site's language (`config.page_lang()`): what `<html lang>` goes
    /// back to on a page with no `lang:` of its own.
    site_lang: String,
    /// Whether the element being emitted sits inside a `Thead`, where a
    /// `Tcell` is a column header (`<th scope="col">`), not a data cell.
    in_thead: bool,
    /// Whether the element being emitted sits inside a `Text`, where a
    /// `Text` is a run of its line (`<span>`), not a paragraph of its own:
    /// a `<p>` inside a `<p>` is closed by the browser, and the words that
    /// were one line broke onto three.
    in_text: bool,
    /// Studio mode: stamp `data-wf-node` ids on rendered elements. Off for
    /// export/release builds, which must contain no debug attributes.
    studio: bool,
    /// Text that calls into the runtime from outside the bundle — the
    /// project's own scripts — read with the bundle when the runtime is
    /// cut down to what is called.
    external_callers: String,
    /// Deterministic node ids keyed by element span (empty unless in studio mode).
    node_ids: NodeMap,
    /// The page, component or app being emitted: whose element a span is.
    node_owner: String,
    /// Whether each page is written as its own chunk (`pages/<Name>.js`),
    /// registered with `WF.page`, rather than into the main bundle.
    split_pages: bool,
    /// The page chunks, `(name, source)`, when `split_pages` is on.
    chunks: Vec<(String, String)>,
    /// The pages with a stylesheet of their own (`pages/<Name>.css`), which
    /// the router loads before drawing them.
    page_sheets: std::collections::BTreeSet<String>,
    /// What the caller already worked out for the program `generate` is
    /// given: its build-time scope and the pages with a sheet of their own.
    given_scope: Option<crate::project::static_eval::Scope>,
    given_sheets: Option<std::collections::BTreeSet<String>>,
    given_json_subjects: Option<Vec<Expr>>,
    /// The next fresh variable name. Per generator, so two builds of one
    /// program in one process emit identical code; and each page numbers
    /// its own from 0, so a page's code is the same whatever comes before
    /// it.
    next_var: std::cell::Cell<usize>,
    /// Each page's and component's key, by its source map name
    /// (`page:Home`, `component:Row`), and the code earlier builds
    /// generated under it.
    kept_code: Option<(HashMap<String, u128>, KeptCode)>,
    /// Each user component's positional prop, when it declares one: a
    /// positional argument at a call binds to it. Absent a declared one,
    /// the first prop, as the static paint has always done.
    component_positional: HashMap<String, String>,
    /// Each user component's declared events, which a call passes handlers
    /// for as `on: { name: fn }`.
    component_events: HashMap<String, Vec<String>>,
    /// The classes the project's scripts declare: a call to one is a
    /// construction, `new C(…)`, since the language has no `new`.
    script_classes: std::collections::HashSet<String>,
    /// What each project script's function says it returns, for the
    /// check every call of it makes.
    script_returns: HashMap<String, crate::syntax::parser::ast::TypeRef>,
    /// Every name the project's scripts declare at their top level —
    /// function, class or value: the script's own global, read as itself.
    script_names: std::collections::HashSet<String>,
    /// Each user component's declared prop names.
    component_props: HashMap<String, Vec<String>>,
    /// The names of what each component's scoped slots hand over, by
    /// component and slot: what a fill's own names stand for.
    component_slot_params: HashMap<String, HashMap<String, Vec<String>>>,
    /// Each page's layout component and the compiled props object it is
    /// called with, when the page names one.
    page_layouts: HashMap<String, (String, String)>,
    /// Each page's `guard:` expression as JavaScript and its `redirect:`,
    /// for pages that have one.
    page_guards: HashMap<String, (String, String)>,
    /// The program draws its own `main`, so the router's box is a `div`.
    own_main: bool,
    /// Every page's path, in declaration order, for a router that lists no
    /// routes of its own.
    page_paths: Vec<(String, String)>,
    /// What the page, component, store or app being emitted declares:
    /// replaced whole at the start of each body, so nothing of one body
    /// is read while emitting the next.
    body: BodyState,
}

/// The per-body state of [`JsCodegen`]: everything that describes the page,
/// component, store or app being emitted. Each body starts from
/// `BodyState::default()` and fills in what it declares; a field set by
/// one body and not reset by the next used to leak — the last page's
/// validated states made the `app` read a `_x_check` only that page
/// declared, and the app threw at boot.
#[derive(Debug, Default)]
struct BodyState {
    /// Track current component/page prop names (not signals)
    current_props: Vec<String>,
    /// The actions the page or component being emitted declares: a call to
    /// one is its own, even where a built-in has the same name.
    own_actions: Vec<String>,
    /// Those of them that await: a call of one is work a button waits for.
    async_actions: Vec<String>,
    /// The element handles the page or component declares with `ref:`,
    /// and the form handles it declares with `Form(bind: name)`.
    refs: Vec<String>,
    /// Each validated state and the handle of the form whose controls bind
    /// it: its `validate` block registers there, and nowhere else.
    field_forms: Vec<(String, String)>,
    /// The handle each unbound `Form` holding a validated field is given,
    /// by the form's place — so its submit asks its rules, as a bound
    /// form's does.
    implicit_forms: Vec<((u32, u32), String)>,
    /// Every `Form(bind: name)` handle of the page or component being
    /// written: `form.valid` reads signals, so what reads it is followed.
    form_handles: Vec<String>,
    /// The states a `validate` block guards, so the control bound to one
    /// shows its message without being told to.
    validated: Vec<String>,
    /// The body being emitted, for reading a state's declared condition.
    current_body: Vec<Statement>,
    /// Every name the page, component or store being emitted declares, at
    /// any depth: a declared `query` is its own, not the browser's.
    own_names: Vec<String>,
    /// Those of them declared only as a `let` in an action's or a
    /// handler's block, which are names only there.
    action_lets: Vec<String>,
    /// The signals the body declares at its top — its states, derived
    /// values, resources and connections — which a top-level `const` of the
    /// same name gives way to.
    body_signals: Vec<String>,
    /// The resources declared in the page or component being emitted: a
    /// reference to one is the resource object, not a signal read.
    resources: Vec<String>,
    /// The route parameters of the page being emitted, read as
    /// `params.<name>`.
    page_params: Vec<String>,
    /// Whose fresh names they are, when the body is a page's (`Home`) or a
    /// component's (`c-Row`): each numbers its own from 0, so an id made
    /// from one names its owner too.
    names_of: Option<String>,
}

impl Default for JsCodegen {
    fn default() -> Self {
        Self::new()
    }
}

/// The program's stores, each after the stores it `use`s (directly or
/// not), and otherwise in the order they are declared. A cycle keeps its
/// declared order: each side then reads the other only once both exist.
fn stores_in_use_order(program: &Program) -> Vec<&StoreDecl> {
    fn visit<'a>(
        s: &'a StoreDecl,
        stores: &[&'a StoreDecl],
        uses: &dyn Fn(&StoreDecl) -> Vec<String>,
        out: &mut Vec<&'a StoreDecl>,
        visiting: &mut Vec<String>,
    ) {
        if out.iter().any(|o| o.name == s.name) || visiting.contains(&s.name) {
            return;
        }
        visiting.push(s.name.clone());
        for name in uses(s) {
            if let Some(dep) = stores.iter().find(|d| d.name == name) {
                visit(dep, stores, uses, out, visiting);
            }
        }
        visiting.pop();
        out.push(s);
    }

    let stores: Vec<&StoreDecl> = program
        .declarations
        .iter()
        .filter_map(|d| match d {
            Declaration::Store(s) => Some(s),
            _ => None,
        })
        .collect();
    let uses = |s: &StoreDecl| -> Vec<String> {
        s.body
            .iter()
            .filter_map(|st| match &st.kind {
                StatementKind::Use(u) => Some(u.store_name.clone()),
                _ => None,
            })
            .collect()
    };
    let mut out: Vec<&StoreDecl> = Vec::new();
    let mut visiting: Vec<String> = Vec::new();
    for s in &stores {
        visit(s, &stores, &uses, &mut out, &mut visiting);
    }
    out
}

impl JsCodegen {
    pub fn new() -> Self {
        Self {
            map_files: None,
            map_file: None,
            pending_mark: None,
            dev: false,
            shapes: Default::default(),
            json_subjects: Vec::new(),
            error_enums: HashMap::new(),
            endpoint_first: HashMap::new(),
            api_names: std::collections::HashSet::new(),
            action_results: Vec::new(),
            offline: None,
            later: Vec::new(),
            consented: Vec::new(),
            consts: Vec::new(),
            static_scope: None,
            env: std::collections::BTreeMap::default(),
            output: String::new(),
            full_runtime: false,
            mangle: false,
            runtime_reached: String::new(),
            runtime_modules: std::cell::OnceCell::new(),
            runtime_report: std::cell::OnceCell::new(),
            runtime_bytes: 0,
            indent: 0,
            fakes: false,
            components: Vec::new(),
            stores: Vec::new(),
            store_async_actions: Vec::new(),
            menu_lists: Vec::new(),
            store_connections: Vec::new(),
            own_connections: Vec::new(),
            store_resources: Vec::new(),
            own_resources: Vec::new(),
            window_opts: None,
            loop_bindings: Vec::new(),
            block_lets: Vec::new(),
            live_at: Vec::new(),
            loop_sources: Vec::new(),
            lambda_params: std::cell::RefCell::new(Vec::new()),
            store_locals: std::cell::RefCell::new(Vec::new()),
            answer_shape: std::cell::RefCell::new(None),
            i18n_default_locale: None,
            i18n_translations: HashMap::new(),
            ssg_mode: false,
            base_path: String::new(),
            app_schemes: Vec::new(),
            page_titles: HashMap::new(),
            page_title_fns: HashMap::new(),
            page_langs: HashMap::new(),
            site_lang: String::new(),
            in_thead: false,
            in_text: false,
            studio: false,
            external_callers: String::new(),
            node_ids: NodeMap::default(),
            node_owner: String::new(),
            split_pages: false,
            chunks: Vec::new(),
            page_sheets: std::collections::BTreeSet::new(),
            given_scope: None,
            given_sheets: None,
            given_json_subjects: None,
            next_var: std::cell::Cell::new(0),
            kept_code: None,
            component_positional: HashMap::new(),
            component_events: HashMap::new(),
            script_classes: std::collections::HashSet::new(),
            script_returns: HashMap::new(),
            script_names: std::collections::HashSet::new(),
            component_props: HashMap::new(),
            component_slot_params: HashMap::new(),
            page_layouts: HashMap::new(),
            page_guards: HashMap::new(),
            own_main: false,
            page_paths: Vec::new(),
            body: BodyState::default(),
        }
    }

    /// A generator for a bundle built in `options`' modes.
    #[must_use]
    pub fn with_options(mut self, options: &JsOptions) -> Self {
        let JsOptions {
            ssg,
            dev,
            split_pages,
            full_runtime,
            offline,
            mangle,
        } = options;
        self.mangle = *mangle;
        self.ssg_mode = *ssg;
        self.dev = *dev;
        self.split_pages = *split_pages;
        self.full_runtime = *full_runtime;
        self.offline = *offline;
        self
    }

    /// Code outside the bundle that calls into the runtime (`WF.clearQueued()`
    /// in a project's script): what it names is kept when the runtime is
    /// cut down to what is called.
    #[must_use]
    pub fn with_external_callers(mut self, code: impl Into<String>) -> Self {
        self.external_callers = code.into();
        self
    }

    /// Write each page as its own chunk, loaded when its route shows
    /// ([`JsOptions::split_pages`]).
    pub fn set_split_pages(&mut self, enabled: bool) {
        self.split_pages = enabled;
    }

    /// The page chunks `generate` set aside, `(page name, source)`.
    pub fn take_chunks(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.chunks)
    }

    pub fn set_i18n(
        &mut self,
        default_locale: String,
        translations: HashMap<String, HashMap<String, String>>,
    ) {
        self.i18n_default_locale = Some(default_locale);
        self.i18n_translations = translations;
    }

    /// Answer the program's endpoints with its fakes, and send nothing: a
    /// test's page, or `wf verify --fakes`.
    pub fn set_fakes(&mut self, enabled: bool) {
        self.fakes = enabled;
    }

    /// [`set_fakes`](Self::set_fakes), as a builder.
    #[must_use]
    pub fn with_fakes(mut self, enabled: bool) -> Self {
        self.fakes = enabled;
        self
    }

    /// Take pre-rendered pages over in place ([`JsOptions::ssg`]).
    pub fn set_ssg(&mut self, enabled: bool) {
        self.ssg_mode = enabled;
    }

    /// A build for the dev server: responses are held to their declared
    /// types at the network boundary ([`JsOptions::dev`]).
    pub fn set_dev(&mut self, enabled: bool) {
        self.dev = enabled;
    }

    /// The shape the runtime holds a response to (`shapeProblem` in
    /// `http.js`), for a declared type: `"s"`, `"n"`, `"b"`, `"m"`, `"*"`,
    /// `["?", s]`, `["l", s]`, `["r", "Name", { field: s }]`, `["e", [cases]]`;
    /// a record's field with a default is `["?", s, default]`.
    /// Emits `value` — a `let`'s — with its declared type given to the
    /// `http` call it awaits (`await http.get(…)`, `try await http.get(…)`),
    /// so the answer is checked against it: `T!` and `T ! E` are `T`'s.
    pub(super) fn with_answer_type(
        &self,
        ty: Option<&TypeRef>,
        value: &Expr,
        emit: impl FnOnce() -> String,
    ) -> String {
        let awaited = match value {
            Expr::Await(inner) => Some(inner.as_ref()),
            Expr::Try(inner) => match inner.as_ref() {
                Expr::Await(inner) => Some(inner.as_ref()),
                other => Some(other),
            },
            _ => None,
        };
        let is_http = matches!(awaited, Some(Expr::MethodCall(obj, verb, _))
            if crate::syntax::parser::ast::HTTP_VERBS.contains(&verb.as_str())
                && matches!(obj.as_ref(), Expr::Identifier(n) if n == "http"));
        let shape = ty.filter(|_| is_http).map(|ty| match ty {
            TypeRef::Result(value, _) => self.shape_of(value, 0),
            other => self.shape_of(other, 0),
        });
        let Some(shape) = shape.filter(|s| s != "\"j\"" && s != "\"*\"") else {
            return emit();
        };
        *self.answer_shape.borrow_mut() = Some(shape);
        let out = emit();
        self.answer_shape.borrow_mut().take();
        out
    }

    fn shape_of(&self, ty: &TypeRef, depth: usize) -> String {
        if depth > 6 {
            return "\"*\"".to_string();
        }
        match ty {
            TypeRef::String => "\"s\"".into(),
            TypeRef::Number => "\"n\"".into(),
            TypeRef::Bool => "\"b\"".into(),
            TypeRef::Map => "\"m\"".into(),
            TypeRef::Any => "\"*\"".into(),
            TypeRef::List(t) => format!("[\"l\", {}]", self.shape_of(t, depth + 1)),
            TypeRef::Optional(t) => format!("[\"?\", {}]", self.shape_of(t, depth + 1)),
            TypeRef::Refined(t, _) => self.shape_of(t, depth),
            TypeRef::Dict(_, v) => format!("[\"d\", {}]", self.shape_of(v, depth + 1)),
            // What a function, a result or nothing is, JSON does not carry.
            TypeRef::Func(..) | TypeRef::Unit | TypeRef::Result(..) => "\"*\"".into(),
            TypeRef::Named(name) if name == "Json" && !self.shapes.0.contains_key(name) => {
                "\"j\"".into()
            }
            TypeRef::Named(name) if self.shapes.0.get(name).is_some_and(|d| d.alias.is_some()) => {
                let alias = self.shapes.0[name].alias.clone().expect("an alias");
                self.shape_of(&alias, depth + 1)
            }
            TypeRef::Named(name) => {
                if let Some(cases) = self.shapes.1.get(name) {
                    let cases: Vec<String> = cases.iter().map(|c| format!("\"{c}\"")).collect();
                    return format!("[\"e\", [{}]]", cases.join(", "));
                }
                if let Some(decl) = self.shapes.0.get(name) {
                    let mut fields: Vec<String> = Vec::new();
                    let mut chain = vec![decl];
                    while let Some(parent) = chain
                        .last()
                        .and_then(|d| d.extends.as_ref())
                        .and_then(|p| self.shapes.0.get(p))
                    {
                        if chain.len() > 8 {
                            break;
                        }
                        chain.push(parent);
                    }
                    let mut seen: Vec<&str> = Vec::new();
                    for d in chain {
                        for f in &d.fields {
                            if seen.contains(&f.name.as_str()) {
                                continue;
                            }
                            seen.push(&f.name);
                            // A field with a default may be left out, and
                            // is then its default, when that is a constant.
                            let shape = self.shape_of(&f.ty, depth + 1);
                            let shape = match &f.default {
                                Some(default) => {
                                    let given = (!matches!(f.ty, TypeRef::Optional(_)))
                                        .then(|| {
                                            crate::project::defaults::Defaults::of_types(
                                                self.shapes.0.values(),
                                            )
                                            .default_json(default)
                                        })
                                        .flatten();
                                    match given {
                                        Some(v) => format!("[\"?\", {shape}, {v}]"),
                                        None => format!("[\"?\", {shape}]"),
                                    }
                                }
                                None => shape,
                            };
                            fields.push(format!(
                                "{}: {shape}",
                                serde_json::to_string(&f.name).unwrap_or_default()
                            ));
                        }
                    }
                    return format!("[\"r\", \"{name}\", {{ {} }}]", fields.join(", "));
                }
                // The types the language brings: each is a plain JSON value.
                match name.as_str() {
                    "Date" | "Time" | "DateTime" | "Url" | "Email" | "Uuid" | "Color"
                    | "Secret" => "\"s\"".into(),
                    "Duration" => "\"n\"".into(),
                    "Money" => {
                        "[\"r\", \"Money\", { \"amount\": \"n\", \"currency\": \"s\" }]".into()
                    }
                    _ => "\"*\"".into(),
                }
            }
        }
    }

    pub fn set_base_path(&mut self, path: String) {
        self.base_path = path;
    }

    /// The site's language, `config.page_lang()`: the `<html lang>` a page
    /// with no `lang:` of its own is shown in.
    pub fn set_site_lang(&mut self, lang: String) {
        self.site_lang = lang;
    }

    /// The router's `lang` option when any page has a language of its own:
    /// the site's, which a page without one goes back to.
    fn router_lang_option(&self) -> Option<String> {
        if self.page_langs.is_empty() {
            return None;
        }
        let lang = if self.site_lang.is_empty() {
            "en"
        } else {
            self.site_lang.as_str()
        };
        Some(format!(
            "lang: {}, dir: \"{}\"",
            serde_json::to_string(lang).unwrap_or_default(),
            if crate::project::i18n::table::is_rtl(lang) {
                "rtl"
            } else {
                "ltr"
            }
        ))
    }

    /// The app's own schemes a frame's address may use
    /// ([`crate::project::config::project::app_schemes`]).
    pub fn set_app_schemes(&mut self, schemes: Vec<String>) {
        self.app_schemes = schemes;
    }

    /// Register the service worker `offline` in the config asks for, and
    /// whether writes made offline are kept (`sync`) ([`JsOptions::offline`]).
    pub fn set_offline(&mut self, sync: bool) {
        self.offline = Some(sync);
    }

    /// The scripts `meta.scripts` loads `"after"` the page, each with its
    /// `meta.integrity` hash when it has one.
    pub fn set_later_scripts(&mut self, scripts: Vec<(String, Option<String>)>) {
        self.later = scripts;
    }

    /// The scripts `meta.scripts` loads only once the reader has accepted
    /// them in a `ConsentBanner`, each with its `meta.integrity` hash.
    pub fn set_consent_scripts(&mut self, scripts: Vec<(String, Option<String>)>) {
        self.consented = scripts;
    }

    /// The values `env.NAME` reads, from the project's config.
    pub fn set_env(&mut self, env: std::collections::BTreeMap<String, serde_json::Value>) {
        self.env = env;
    }

    /// Ship the whole runtime, for a site whose own scripts reach for `WF`
    /// in ways a build cannot see ([`JsOptions::full_runtime`]).
    pub fn set_full_runtime(&mut self, full: bool) {
        self.full_runtime = full;
    }

    /// The runtime modules the last `generate` kept, and what they weighed.
    pub fn runtime_stats(&self) -> (&[&'static str], usize) {
        let modules = self
            .runtime_modules
            .get_or_init(|| self.runtime_report().iter().map(|k| k.name).collect());
        (modules, self.runtime_bytes)
    }

    /// Each kept module, with its size and what reached it.
    pub fn runtime_report(&self) -> &[runtime::Kept] {
        self.runtime_report
            .get_or_init(|| runtime::report(&self.runtime_reached, self.full_runtime))
    }

    /// Write source map markers (`build.sourcemap`): `files` names each
    /// declaration's source, by its `map_key`, as an index into the map's
    /// sources.
    pub fn set_sourcemap(&mut self, files: HashMap<String, usize>) {
        self.map_files = Some(files);
    }

    /// The key a declaration's source is found by: its kind and its name.
    pub fn map_key(decl: &Declaration) -> Option<String> {
        Some(match decl {
            Declaration::Component(c) => format!("component:{}", c.name),
            Declaration::Page(p) => format!("page:{}", p.name),
            Declaration::Store(s) => format!("store:{}", s.name),
            Declaration::Api(a) => format!("api:{}", a.name),
            Declaration::App(_) => "app".to_string(),
            _ => return None,
        })
    }

    /// The declaration `key` is being emitted: its statements are marked.
    fn map_start(&mut self, key: &str) {
        if let Some(files) = &self.map_files {
            self.map_file = files.get(key).copied();
        }
    }

    /// Its code is done: what follows is the compiler's own.
    fn map_end(&mut self) {
        if self.map_files.is_some() {
            self.map_file = None;
            self.pending_mark = Some(crate::web::codegen::sourcemap::end_marker());
        }
    }

    /// The statement at `span` begins: the next line written is marked.
    fn map_at(&mut self, span: Span) {
        if let Some(file) = self.map_file
            && span.line > 0
        {
            self.pending_mark = Some(crate::web::codegen::sourcemap::marker(
                file, span.line, span.col,
            ));
        }
    }

    /// The build-time scope of the program the next `generate` is given
    /// (`Scope::from_program_with_env` with no page's state), when the
    /// caller has it: a build works it out once for this and the static
    /// paint.
    pub fn set_static_scope(&mut self, scope: crate::project::static_eval::Scope) {
        self.given_scope = Some(scope);
    }

    /// The pages of the program the next `generate` is given that have a
    /// sheet of their own under `split_pages` — the keys of
    /// `scoped_css::split_rules(program).pages` — when the caller has them.
    pub fn set_page_sheets(&mut self, pages: std::collections::BTreeSet<String>) {
        self.given_sheets = Some(pages);
    }

    /// What a `match` over `Json` is over in the program the next
    /// `generate` is given — [`json_subjects_of`] it — when the caller has
    /// it: a build works it out beside other work.
    pub fn set_json_subjects(&mut self, subjects: Vec<Expr>) {
        self.given_json_subjects = Some(subjects);
    }

    /// Each page's and component's code is taken from `kept` when it holds
    /// its key, and kept there when it does not. `keys` names them as a
    /// source map does — `page:Home`, `component:Row` — and one it does not
    /// name is generated as it always is.
    pub fn keep_code(&mut self, keys: HashMap<String, u128>, kept: KeptCode) {
        self.kept_code = Some((keys, kept));
    }

    /// Enable studio mode and supply the node-identity map. When enabled, each
    /// element's root gets `data-wf-node="<id>"`.
    pub fn set_studio(&mut self, node_ids: NodeMap) {
        self.studio = true;
        self.node_ids = node_ids;
    }

    /// A `WF.signal(value)` initializer, wrapped so `WF.__debug.state()` can see it
    /// by name in studio mode. Export builds emit the plain signal (unchanged).
    fn signal_init(&self, name: &str, value: &str) -> String {
        if self.studio {
            format!("WF.__reg(\"{name}\", WF.signal({value}))")
        } else {
            format!("WF.signal({value})")
        }
    }

    /// A `WF.signal` or, for `persist`, a `WF.persist` keyed by the owner
    /// and the name, so a page and a store may each have a `theme`.
    fn state_init(&mut self, owner: &str, s: &StateDecl, value: &str) -> String {
        if s.persist {
            let key = format!("{owner}.{}", s.name);
            // A page's `persist` takes the same policy a store's does:
            // where it is written, the version of its shape, whether
            // another tab's write is adopted, and how an older value is
            // brought forward.
            // `key: id` tells one instance's value from another's, and
            // is followed as state: `key: Project.id` keeps one per project.
            let policy = match self.persist_policy(s, None) {
                p if p == "{  }" => String::new(),
                p => format!(", {p}"),
            };
            let init = format!("WF.persist(\"{key}\", {value}{policy})");
            if self.studio {
                format!("WF.__reg(\"{}\", {init})", s.name)
            } else {
                init
            }
        } else {
            self.signal_init(&s.name, value)
        }
    }

    /// A `WF.computed(() => body)` initializer, registered in studio mode.
    fn computed_init(&self, name: &str, body: &str) -> String {
        if self.studio {
            format!("WF.__reg(\"{name}\", WF.computed(() => {body}))")
        } else {
            format!("WF.computed(() => {body})")
        }
    }

    /// The `data-wf-node` attrs-object entry for this element, or `None` when not
    /// in studio mode or the node has no id. Formatted as a JS object property
    /// (`"data-wf-node": "<id>"`) ready to push into an element's attrs list.
    fn wf_node_entry(&self, ui: &UIElement) -> Option<String> {
        if !self.studio {
            return None;
        }
        self.node_ids
            .id_in(&self.node_owner, ui.span)
            .map(|id| format!("\"data-wf-node\": \"{id}\""))
    }

    /// Leading-comma form (`, "data-wf-node": "<id>"`) for splicing into an
    /// existing JS attrs object literal built inline by a special emitter; empty
    /// when not in studio mode / the node has no id.
    fn wf_node_inline(&self, ui: &UIElement) -> String {
        self.wf_node_entry(ui)
            .map(|e| format!(", {e}"))
            .unwrap_or_default()
    }

    /// One entry of the router's table: the path, the page's title (so the
    /// router can set `document.title`), and how to render it.
    /// What drawing a page needs of its route: its title, its language and
    /// the layout that frames it, as the fields of a route entry, each
    /// followed by `, `.
    fn route_drawing(&self, page: &str) -> String {
        let title = match (self.page_title_fns.get(page), self.page_titles.get(page)) {
            (Some(f), _) => format!("title: (params) => {f}, "),
            (None, Some(t)) => format!("title: {}, ", js_str(t)),
            (None, None) => String::new(),
        };
        // A page in a language of its own: the router puts it on `<html>`.
        let lang = match self.page_langs.get(page) {
            Some(lang) => format!(
                "lang: {}, dir: \"{}\", ",
                serde_json::to_string(lang).unwrap_or_default(),
                if crate::project::i18n::table::is_rtl(lang) {
                    "rtl"
                } else {
                    "ltr"
                }
            ),
            None => String::new(),
        };
        // The layout that frames the page, called with the page as its
        // default slot.
        let layout = match self.page_layouts.get(page) {
            Some((name, args)) => format!(
                "layout: (page, params) => Component_{}({}, {{ children: () => page(params) }}), ",
                js_component(name),
                args
            ),
            None => String::new(),
        };
        format!("{title}{lang}{layout}")
    }

    /// The line a page's chunk ends on: it registers the page, with what
    /// drawing it needs of its route, which the route table then leaves out.
    fn page_registration(&self, page: &str) -> String {
        let drawing = self.route_drawing(page);
        if drawing.is_empty() {
            format!("WF.page(\"{page}\", Page_{page});")
        } else {
            format!(
                "WF.page(\"{page}\", Page_{page}, {{ {} }});",
                drawing.trim_end_matches(", ")
            )
        }
    }

    fn route_entry(&self, path: &str, page: &str) -> String {
        // `guard:` must hold for the route to render; `redirect:` is where
        // the reader goes otherwise. It is checked before the page is
        // fetched, so it stays in the table.
        let guard = match self.page_guards.get(page) {
            Some((guard, redirect)) => {
                format!("guard: () => ({guard}), redirect: {}, ", js_str(redirect))
            }
            None => String::new(),
        };
        if self.split_pages {
            // The page's chunk brings its title, language and layout
            // (`page_registration`): a site of hundreds of pages would
            // otherwise send every one of them with every page.
            let css = if self.page_sheets.contains(page) {
                format!("css: \"{page}\", ")
            } else {
                String::new()
            };
            format!(
                "{{ path: {}, {}{}page: {} }},",
                js_str(path),
                css,
                guard,
                js_str(page)
            )
        } else {
            format!(
                "{{ path: {}, {}{}render: (params) => Page_{}(params) }},",
                js_str(path),
                self.route_drawing(page),
                guard,
                page
            )
        }
    }

    /// A `Chart`'s or a `QrCode`'s SVG, when every argument is known at build
    /// time (a literal, a `const`, a `data` file).
    fn static_graphic(&self, name: &str, ui: &UIElement) -> Option<String> {
        let scope = self.static_scope.as_ref()?;
        let mut named = Vec::new();
        let mut positional = None;
        for arg in &ui.args {
            match arg {
                Arg::Named(k, e) => {
                    let v = crate::project::static_eval::eval(e, scope)?;
                    named.push((k.clone(), v.to_json()));
                }
                Arg::Positional(e) => {
                    positional = Some(crate::project::static_eval::eval(e, scope)?.to_json());
                }
            }
        }
        crate::web::codegen::charts::graphic(name, positional.as_ref(), &named, &ui.modifiers)
    }

    pub fn generate(&mut self, program: &Program) -> String {
        self.own_main = crate::syntax::parser::ast::draws_its_own_main(program);
        self.static_scope = Some(self.given_scope.take().unwrap_or_else(|| {
            crate::project::static_eval::Scope::from_program_with_env(program, &[], &self.env)
        }));
        if self.split_pages {
            self.page_sheets = self.given_sheets.take().unwrap_or_else(|| {
                crate::project::scoped_css::split_rules(program)
                    .pages
                    .into_keys()
                    .collect()
            });
        }

        // What a `match` over `Json` is over.
        self.json_subjects = self
            .given_json_subjects
            .take()
            .unwrap_or_else(|| json_subjects_of(program));
        // The records and enums a type's shape names: what `decode` holds a
        // value to, and a dev build's responses.
        {
            for decl in &program.declarations {
                match decl {
                    Declaration::Type(t) => {
                        self.shapes.0.insert(t.name.clone(), t.clone());
                    }
                    Declaration::Enum(e) => {
                        let statuses: Vec<(u16, String, TypeRef)> = e
                            .cases
                            .iter()
                            .filter_map(|c| {
                                Some((c.status?, c.name.clone(), c.fields.first()?.ty.clone()))
                            })
                            .collect();
                        if !statuses.is_empty() {
                            self.error_enums.insert(e.name.clone(), statuses);
                        }
                        self.shapes.1.insert(
                            e.name.clone(),
                            e.cases.iter().map(|c| c.name.clone()).collect(),
                        );
                    }
                    Declaration::Api(a) => {
                        self.api_names.insert(a.name.clone());
                        for e in &a.endpoints {
                            if let Some(first) = e.params.first() {
                                self.endpoint_first
                                    .insert(format!("{}.{}", a.name, e.name), first.name.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // First pass: collect component and store names
        for decl in &program.declarations {
            match decl {
                Declaration::Script(script) => {
                    for n in &script.names {
                        if matches!(n.kind, crate::syntax::js_scan::NameKind::Class { .. }) {
                            self.script_classes.insert(n.name.clone());
                        }
                        if matches!(n.kind, crate::syntax::js_scan::NameKind::Function { .. })
                            && let Some(returns) = n
                                .doc
                                .as_deref()
                                .map(crate::check::jsdoc::parse)
                                .and_then(|d| d.returns)
                        {
                            self.script_returns.insert(
                                n.name.clone(),
                                crate::syntax::js_scan::jsdoc_typeref(&returns),
                            );
                        }
                        self.script_names.insert(n.name.clone());
                    }
                }
                Declaration::Component(c) => {
                    self.components.push(c.name.clone());
                    self.component_props.insert(
                        c.name.clone(),
                        c.props.iter().map(|p| p.name.clone()).collect(),
                    );
                    let positional = c
                        .props
                        .iter()
                        .find(|p| p.positional)
                        .or_else(|| c.props.first())
                        .map(|p| p.name.clone());
                    if let Some(name) = positional {
                        self.component_positional.insert(c.name.clone(), name);
                    }
                    self.component_events.insert(
                        c.name.clone(),
                        c.events.iter().map(|e| e.name.clone()).collect(),
                    );
                    self.component_slot_params.insert(
                        c.name.clone(),
                        c.slots
                            .iter()
                            .filter(|s| !s.params.is_empty())
                            .map(|s| {
                                (
                                    s.name.clone().unwrap_or_else(|| "children".to_string()),
                                    s.params.iter().map(|p| p.name.clone()).collect(),
                                )
                            })
                            .collect(),
                    );
                }
                Declaration::Store(s) => {
                    self.stores.push(s.name.clone());
                    for stmt in &s.body {
                        if let StatementKind::Connection(c) = &stmt.kind {
                            self.store_connections
                                .push((s.name.clone(), c.name.clone()));
                        }
                        if let StatementKind::Resource(r) = &stmt.kind {
                            self.store_resources.push((s.name.clone(), r.name.clone()));
                        }
                        if let StatementKind::Action(a) = &stmt.kind
                            && crate::syntax::parser::ast::awaits(&a.body)
                        {
                            self.store_async_actions
                                .push((s.name.clone(), a.name.clone()));
                        }
                    }
                }
                // A service is a name in scope like a store's, not a
                // signal, so it is read as it is written.
                Declaration::Api(a) => self.stores.push(a.name.clone()),
                Declaration::Const(c) => self.consts.push(c.name.clone()),
                Declaration::Page(p) => {
                    if let Some(title) = &p.title {
                        self.page_titles.insert(p.name.clone(), title.clone());
                    }
                    if let Some(lang) = &p.lang {
                        self.page_langs.insert(p.name.clone(), lang.clone());
                    }
                    if !p.path.is_empty() {
                        self.page_paths.push((p.path.clone(), p.name.clone()));
                    }
                }
                _ => {}
            }
        }
        // A layout's props are compiled once the component names are known.
        for decl in &program.declarations {
            if let Declaration::Page(p) = decl
                && let Some(layout) = &p.layout
            {
                // The layout is called with the route's parameters, so its
                // arguments read them: `layout: Shell(crumb: "Build {hash}")`.
                // Without them in scope a parameter named after a browser
                // value — `hash` — compiled to `location.hash`.
                self.body.page_params = p.params.iter().map(|p| p.name.clone()).collect();
                let args = self.emit_component_args(&layout.name, &layout.args);
                self.body.page_params.clear();
                self.page_layouts
                    .insert(p.name.clone(), (layout.name.clone(), args));
            }
            // `title: "{post.title} — Blog"`: worked out from the route's
            // parameters on each visit, as the build worked it out per file.
            if let Declaration::Page(p) = decl
                && let Some(expr) = &p.title_expr
            {
                self.body.page_params = p.params.iter().map(|p| p.name.clone()).collect();
                let js = self.emit_expr(expr);
                self.body.page_params.clear();
                self.page_title_fns
                    .insert(p.name.clone(), format!("String({js})"));
            }
            // A guard reads stores, which are in scope at the route table.
            if let Declaration::Page(p) = decl
                && let Some(guard) = &p.guard
            {
                let js = self.emit_expr(guard);
                let redirect = p.redirect.clone().unwrap_or_else(|| "/".to_string());
                self.page_guards.insert(p.name.clone(), (js, redirect));
            }
        }

        // Emit base path and SSG mode flag
        if !self.base_path.is_empty() {
            self.emit_line(&format!("WF.setBasePath({});", js_str(&self.base_path)));
        }
        if !self.app_schemes.is_empty() {
            self.emit_line(&format!(
                "WF.allowSchemes({});",
                serde_json::to_string(&self.app_schemes).unwrap_or_default()
            ));
        }
        // The service worker, when the config names `offline`.
        if let Some(sync) = self.offline {
            self.emit_line(&format!("WF.offline({{ sync: {sync} }});"));
        }
        if self.ssg_mode {
            self.emit_line("WF.setSsgMode(true);");
        }
        // Scripts nothing on the page waits for, asked for once it has
        // painted.
        let lists = [
            ("loadAfter", self.later.clone()),
            ("consentScripts", self.consented.clone()),
        ];
        for (call, scripts) in lists {
            if scripts.is_empty() {
                continue;
            }
            let list: Vec<String> = scripts
                .iter()
                .map(|(src, integrity)| {
                    let src = serde_json::to_string(src).unwrap_or_default();
                    match integrity {
                        Some(hash) => format!(
                            "{{ src: {src}, integrity: {} }}",
                            serde_json::to_string(hash).unwrap_or_default()
                        ),
                        None => format!("{{ src: {src} }}"),
                    }
                })
                .collect();
            let line = format!("WF.{call}([{}]);", list.join(", "));
            self.emit_line(&line);
        }

        // Emit i18n setup if configured
        self.emit_i18n_setup();

        // The project's `env` and its constants, before anything reads them.
        self.emit_line(&format!(
            "const env = {};",
            serde_json::to_string(&self.env).unwrap_or_else(|_| "{}".to_string())
        ));
        for decl in &program.declarations {
            if let Declaration::Const(c) = decl {
                let value = self.emit_expr(&c.value);
                self.emit_line(&format!("const {} = {};", top_level(&c.name), value));
            }
        }

        // What answers the endpoints in place of the network, on a page a
        // test opens.
        if self.fakes {
            self.emit_fakes(program);
        }

        // Middleware, which a service's chain names when it is made.
        for decl in &program.declarations {
            if let Declaration::Middleware(m) = decl {
                self.emit_middleware(m);
            }
        }

        // Emit services, which a store's actions may call.
        for decl in &program.declarations {
            if let Declaration::Api(a) = decl
                && !a.name.contains('.')
            {
                self.map_start(&format!("api:{}", a.name));
                self.emit_api(a);
                self.map_end();
            }
        }
        // Then each group, onto its service.
        for decl in &program.declarations {
            if let Declaration::Api(a) = decl
                && a.name.contains('.')
            {
                self.map_start(&format!("api:{}", a.name));
                self.emit_api(a);
                self.map_end();
            }
        }

        // Emit stores, each after the stores it `use`s: a store is built on
        // its first read, and a read while the script still runs (a page's
        // first paint, another store's persisted key) must not meet a store
        // still in its temporal dead zone. A derived value that first ran
        // there kept what it got, and followed nothing.
        for s in stores_in_use_order(program) {
            self.map_start(&format!("store:{}", s.name));
            self.emit_store(s);
            self.map_end();
        }

        // Emit components
        for decl in &program.declarations {
            if let Declaration::Component(c) = decl {
                let name = format!("component:{}", c.name);
                self.map_start(&name);
                self.emit_kept(&name, |g| g.emit_component(c));
                self.map_end();
            }
        }

        // Emit pages: into the bundle, or each into its own chunk that
        // registers itself with the runtime when it runs.
        for decl in &program.declarations {
            if let Declaration::Page(p) = decl {
                self.map_start(&format!("page:{}", p.name));
                if self.split_pages {
                    let saved = std::mem::take(&mut self.output);
                    let indent = std::mem::replace(&mut self.indent, 0);
                    self.emit_kept(&format!("page:{}", p.name), |g| g.emit_page(p));
                    self.map_end();
                    let registration = self.page_registration(&p.name);
                    self.emit_line(&registration);
                    let chunk = std::mem::replace(&mut self.output, saved);
                    self.indent = indent;
                    self.chunks.push((p.name.clone(), chunk));
                } else {
                    self.emit_kept(&format!("page:{}", p.name), |g| g.emit_page(p));
                    self.map_end();
                }
            }
        }

        // Emit app (router setup)
        for decl in &program.declarations {
            if let Declaration::App(a) = decl {
                self.map_start("app");
                self.emit_app(a);
                self.map_end();
            }
        }

        // If no App declaration, auto-mount first page
        let has_app = program
            .declarations
            .iter()
            .any(|d| matches!(d, Declaration::App(_)));
        if !has_app {
            let pages: Vec<&PageDecl> = program
                .declarations
                .iter()
                .filter_map(|d| {
                    if let Declaration::Page(p) = d {
                        Some(p)
                    } else {
                        None
                    }
                })
                .collect();

            if pages.len() == 1 {
                let mount_fn = if self.ssg_mode { "hydrate" } else { "mount" };
                // Into the main landmark, not the bare container: a page with no
                // router still needs one, and the skip link still has to land.
                if self.split_pages {
                    self.emit_line(&format!(
                        "WF.loadPage(\"{}\", (page) => WF.{}(() => page({{}}), WF.mainOf(document.getElementById('app'))));",
                        pages[0].name, mount_fn
                    ));
                } else {
                    self.emit_line(&format!(
                        "WF.{}(() => Page_{}({{}}), WF.mainOf(document.getElementById('app')));",
                        mount_fn, pages[0].name
                    ));
                }
            } else if !pages.is_empty() {
                // Auto-create router from page paths
                self.emit_line("(function() {");
                self.indent += 1;
                self.emit_line("const routes = [");
                self.indent += 1;
                for p in &pages {
                    let entry = self.route_entry(&p.path, &p.name);
                    self.emit_line(&entry);
                }
                self.indent -= 1;
                self.emit_line("];");
                if self.ssg_mode {
                    self.emit_line(
                        "const container = WF.mainOf(WF.hydrating(document.getElementById('app')));",
                    );
                } else {
                    self.emit_line("const container = WF.mainOf(document.getElementById('app'));");
                }
                match self.router_lang_option() {
                    Some(lang) => {
                        self.emit_line(&format!("WF.router(routes, container, {{ {lang} }});"));
                    }
                    None => self.emit_line("WF.router(routes, container);"),
                }
                self.indent -= 1;
                self.emit_line("})();");
            }
        }

        // The runtime goes on last, once the program is written: what it
        // needs is read from the program — every `WF.<name>` in the bundle
        // and in every page chunk — so the set cannot drift from the places
        // that emit a call. `full_runtime` ships all of it.
        let mut reached = self.output.clone();
        for (_, chunk) in &self.chunks {
            reached.push_str(chunk);
        }
        if self.studio {
            // The studio drives `WF.__debug` from outside the bundle.
            reached.push_str("WF.__debug");
        }
        if self.dev {
            // The dev server's stores panel reads and rewinds the stores.
            reached.push_str(" WF.storeSnapshot WF.restoreStore WF.watchStores");
        }
        // A project's own scripts may call into the runtime too.
        reached.push_str(&self.external_callers);
        self.runtime_report = std::cell::OnceCell::new();
        self.runtime_modules = std::cell::OnceCell::new();
        let mut out = runtime::assemble_with(&reached, self.full_runtime, self.mangle);
        self.runtime_reached = reached;
        self.runtime_bytes = out.len();
        out.push('\n');
        out.push_str(&self.output);
        self.output = out;
        self.output.clone()
    }

    // ─── Store ───────────────────────────────────────

    // ─── i18n ────────────────────────────────────────

    // ─── Component ───────────────────────────────────

    // ─── Page ────────────────────────────────────────

    // ─── App ─────────────────────────────────────────

    // ─── DOM-building statement emitter ──────────────

    // ─── UI Element ──────────────────────────────────

    // ─── Special component emitters ──────────────────

    // ─── Control flow (DOM) ──────────────────────────

    // ─── Statement (imperative, non-DOM) ─────────────

    // ─── Expression emitter ──────────────────────────

    // ─── Helpers ─────────────────────────────────────

    /// `WF.live(…)` for the elements the function begun at `start` hands to
    /// a closure of its own, so a pre-rendered page taken over in place
    /// keeps those as drawn (see `capture`). Only a static build takes a
    /// page over.
    fn emit_held_elements(&mut self, start: usize) {
        if !self.ssg_mode {
            return;
        }
        let held = crate::web::codegen::capture::captured_elements(&self.output[start..]);
        if !held.is_empty() {
            self.emit_line(&format!("WF.live({});", held.join(", ")));
        }
    }

    /// A page's or a component's code, which `emit` writes: as an earlier
    /// build generated it when the key the build gave for `name` is one it
    /// was kept under, else generated now.
    fn emit_kept(&mut self, name: &str, emit: impl FnOnce(&mut Self)) {
        let kept = self
            .kept_code
            .as_ref()
            .filter(|_| self.indent == 0)
            .and_then(|(keys, kept)| Some((*keys.get(name)?, kept.clone())));
        let Some((key, kept)) = kept else {
            self.emit_numbered(emit);
            return;
        };
        // The mark the declaration before left begins the first line,
        // which is not indented: it is written here, outside what is kept,
        // as that line would have begun with it.
        if let Some(mark) = self.pending_mark.take() {
            self.output.push_str(&mark);
        }
        if let Some(code) = kept.get(key) {
            self.output.push_str(&code);
            return;
        }
        let start = self.output.len();
        self.emit_numbered(emit);
        kept.keep(key, self.output[start..].to_string());
    }

    /// What `emit` writes — a page or a component, one function — with its
    /// fresh names counted from 0: they are the function's own, so nothing
    /// written before it changes what it is.
    fn emit_numbered(&mut self, emit: impl FnOnce(&mut Self)) {
        let outer = self.next_var.replace(0);
        emit(self);
        self.next_var.set(outer);
    }

    fn emit_line(&mut self, text: &str) {
        let indent = "  ".repeat(self.indent);
        let mark = self.pending_mark.take().unwrap_or_default();
        self.output.push_str(&format!("{indent}{mark}{text}\n"));
    }

    /// What tells the element `var` holds from every other in an id the
    /// generator makes for it (`wf-dlg-…`): the variable's number, which
    /// in a page or a component is its own, so its name goes with it — a
    /// page's dialog may be open beside the shell's, or a component's. A
    /// page's is `Home-3`, a component's `c-Row-3` (a name has no `-`), the
    /// rest's a bare number.
    fn id_part(&self, var: &str) -> String {
        let n = var.trim_start_matches("_e");
        match &self.body.names_of {
            Some(owner) => format!("{owner}-{n}"),
            None => n.to_string(),
        }
    }

    fn fresh_var(&self) -> String {
        let n = self.next_var.get();
        self.next_var.set(n + 1);
        format!("_e{n}")
    }

    fn emit_component_args(&self, component: &str, args: &[Arg]) -> String {
        let mut parts = Vec::new();
        for arg in args {
            match arg {
                // A motion marker lands on the component's root, not in its props.
                Arg::Named(name, _) if name.starts_with("data-wf-") => {}
                Arg::Named(name, expr) => {
                    let key = if name.contains('-') {
                        format!("\"{name}\"")
                    } else {
                        name.clone()
                    };
                    let value = self.emit_expr(expr);
                    // A value that reads state is handed over as a getter, so
                    // the component tracks it instead of copying it once.
                    if self.is_reactive(&value) {
                        parts.push(format!("get {key}() {{ return {value}; }}"));
                    } else {
                        parts.push(format!("{key}: {value}"));
                    }
                }
                // A positional argument binds to the component's positional
                // prop. It used to be written into the object bare, which is
                // not a property.
                Arg::Positional(expr) => {
                    if let Some(prop) = self.component_positional.get(component) {
                        let value = self.emit_expr(expr);
                        if self.is_reactive(&value) {
                            parts.push(format!("get {prop}() {{ return {value}; }}"));
                        } else {
                            parts.push(format!("{prop}: {value}"));
                        }
                    }
                }
            }
        }
        if parts.is_empty() {
            "{}".to_string()
        } else {
            format!("{{ {} }}", parts.join(", "))
        }
    }
}

/// The order routes are matched in: the more specific first — every static
/// segment before a `:param`, and the catch-all `*` last — so that neither
/// the order of `Route`s nor of pages, which is file-system order, can
/// shadow a route.
fn route_order(path: &str) -> (bool, usize, std::cmp::Reverse<usize>) {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let wildcard = path.trim() == "*" || segments.contains(&"*");
    let params = segments.iter().filter(|s| s.starts_with(':')).count();
    let statics = segments
        .iter()
        .filter(|s| !s.starts_with(':') && **s != "*")
        .count();
    (wildcard, params, std::cmp::Reverse(statics))
}

/// Whether `ui` directly contains a `Parent.Sub` element.
fn has_subcomponent(ui: &UIElement, parent: &str, sub: &str) -> bool {
    ui.children.iter().any(|stmt| {
        matches!(&stmt.kind, StatementKind::UIElement(child)
            if matches!(&child.component, ComponentRef::SubComponent(p, s)
                if p == parent && s == sub))
    })
}

// ─── Utility functions ──────────────────────────────────

impl BindTarget {
    /// `$V` alone, not the start of a live binding's accessor (`$Vendor()`).
    fn write(&self, value: &str) -> String {
        let mut out = String::with_capacity(self.write.len() + value.len());
        let mut rest = self.write.as_str();
        while let Some(at) = rest.find("$V") {
            let after = &rest[at + 2..];
            out.push_str(&rest[..at]);
            if after
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                out.push_str("$V");
            } else {
                out.push_str(value);
            }
            rest = after;
        }
        out.push_str(rest);
        out
    }
}

impl JsCodegen {}

fn animation_of(ui: &UIElement) -> Option<String> {
    for arg in &ui.args {
        match arg {
            // An element that waits to be scrolled to keeps its animation
            // here, where no class picks it up at the first paint.
            Arg::Named(key, Expr::StringLiteral(name)) if key == "data-wf-enter" => {
                return Some(name.clone());
            }
            Arg::Named(key, Expr::EnumCase(case)) if key == "animate" => {
                return Some(case.clone());
            }
            _ => {}
        }
    }
    ui.modifiers
        .iter()
        .find(|m| crate::project::themes::prune::ANIMATIONS.contains(&m.as_str()))
        .cloned()
}

/// The keys `WF.el` gives to a runtime module rather than writing them as
/// attributes — every `attrHook` the runtime registers. Each puts markup in
/// the element: `html` (what `Unsafe.Html` draws), `markdown`, `highlight`.
pub const RUNTIME_KEYS: &[&str] = &["html", "markdown", "highlight"];

/// The key an author's named argument goes to `WF.el` under, to be written
/// as an attribute: quoted when it is hyphenated (`"aria-label"`), and
/// spelled `"attr:html"` when it is one of the runtime's own keys, so that
/// `Stack(html: text)` is an `html` attribute, as `C04` says, and never
/// markup — the one way markup goes in is `Unsafe.Html`.
pub(crate) fn attr_key(key: &str) -> String {
    if RUNTIME_KEYS.contains(&key) {
        format!("\"attr:{key}\"")
    } else if key.contains('-') {
        format!("\"{key}\"")
    } else {
        key.to_string()
    }
}

/// The call that keeps a link's `active` class and `aria-current` with the
/// route. A link whose address has a query is the page's only when the
/// query matches too, so it is handed `WF.query` — which brings that module
/// only into a program that has one. `own` is the `aria-current:` the link's
/// author wrote, compiled: a value of theirs is never replaced, and while
/// it is `null` the router marks the link as it would any other.
fn active_link(
    var: &str,
    href: &str,
    prefix: impl std::fmt::Display,
    own: Option<String>,
) -> String {
    let query = if href.contains('?') {
        "WF.query"
    } else {
        "null"
    };
    match (query, own) {
        ("null", None) => format!("WF.activeLink({var}, {href}, {prefix});"),
        (q, None) => format!("WF.activeLink({var}, {href}, {prefix}, {q});"),
        (q, Some(own)) => format!("WF.activeLink({var}, {href}, {prefix}, {q}, () => {own});"),
    }
}

impl JsCodegen {
    /// The `aria-current:` an element's author wrote, compiled.
    fn own_aria_current(&mut self, ui: &UIElement) -> Option<String> {
        ui.args.iter().find_map(|a| match a {
            Arg::Named(k, v) if k == "aria-current" => Some(self.emit_expr(v)),
            _ => None,
        })
    }
}

impl JsCodegen {
    /// How a `try` passes an error up in an action that returns `returns`,
    /// and whether its result holds a value; `None` when it declares no
    /// result.
    pub(super) fn result_target(&self, returns: Option<&TypeRef>) -> Option<(&'static str, bool)> {
        let TypeRef::Result(value, error) = returns? else {
            return None;
        };
        let target = match error.as_deref() {
            None => "http",
            Some(TypeRef::Named(n)) if n == "HttpError" => "http",
            Some(TypeRef::Named(n))
                if self
                    .shapes
                    .1
                    .get(n)
                    .is_some_and(|cases| cases.iter().any(|c| c == "http")) =>
            {
                "enum"
            }
            Some(_) => "same",
        };
        Some((target, **value != TypeRef::Unit))
    }

    /// Open the body of an action that declares a result: what `try` throws
    /// up in it comes back as its `.err`, and the outcome is kept as the
    /// action's `.result` — by `setter`, a page's signal, when there is one.
    pub(super) fn open_result_action(&mut self, returns: Option<&TypeRef>, is_async: bool) {
        let target = self.result_target(returns);
        self.action_results.push(target);
        if target.is_some() {
            self.emit_line(if is_async {
                "const $out = await (async () => {"
            } else {
                "const $out = (() => {"
            });
            self.indent += 1;
            self.emit_line("try {");
            self.indent += 1;
        }
    }

    /// Close what [`Self::open_result_action`] opened: an action whose
    /// result holds no value is `.ok` when it ends.
    pub(super) fn close_result_action(&mut self, setter: Option<&str>) {
        if let Some(Some((_, has_value))) = self.action_results.pop() {
            if !has_value {
                self.emit_line("return \"ok\";");
            }
            self.indent -= 1;
            self.emit_line("} catch ($tried) {");
            self.emit_line("  if ($tried && $tried.wfTried) return [\"err\", $tried.error];");
            self.emit_line("  throw $tried;");
            self.emit_line("}");
            self.indent -= 1;
            self.emit_line("})();");
            if let Some(setter) = setter {
                self.emit_line(&format!("{setter}.set($out);"));
            }
            self.emit_line("return $out;");
        }
    }

    /// How an action that shows a change before the server agrees opens
    /// the wrapper that takes it back. An action whose result holds no
    /// value goes on past it to its `.ok`, so it does not return there.
    pub(super) fn attempt_opener(&self, is_async: bool) -> &'static str {
        let unit = matches!(self.action_results.last(), Some(Some((_, false))));
        match (unit, is_async) {
            (true, true) => "await WF.attempt(async () => {",
            (true, false) => "WF.attempt(async () => {",
            (false, true) => "return await WF.attempt(async () => {",
            (false, false) => "return WF.attempt(async () => {",
        }
    }

    /// Whether an action declares a result, and so keeps `.result`.
    pub(super) fn declares_result(a: &crate::syntax::parser::ast::ActionDecl) -> bool {
        matches!(a.returns, Some(TypeRef::Result(..)))
    }
}
