//! Resolution of the new grammar against the registry and the program's own
//! declarations: [`check`] and [`lower`].
//!
//! The parser cannot know whether `.lg` on a `Button` is a size or a typo:
//! that is the registry's knowledge for a built-in, and the `component`
//! declaration's for one the author wrote. [`check`] asks, and reports
//! every flag, prop, case, event, slot and part that resolves to nothing;
//! [`lower`] rewrites the ones that resolve into the vocabulary the code
//! generators read — modifier words, string cases, attribute arguments —
//! and draws the built-ins that are drawn as others as what they are made
//! of.
//!
//! `lower` is idempotent.

mod deprecated;
mod expand;
pub(crate) mod script;
pub mod types;

use crate::diagnostics::error::Diagnostic;
use crate::registry::{self, ComponentSig, Flag, Legacy, PropType, Sink, UNIVERSAL_PROPS};
use crate::syntax::parser::ast::{
    AnimateConfig, Arg, ArmPattern, ComponentDecl, ComponentRef, Declaration, EnumDecl,
    EventHandler, Expr, IfStmt, Program, Span, Statement, StatementKind, StringPart, StyleBlock,
    StyleProperty, TypeDecl, TypeRef, UIElement, walk_exprs_mut,
};
use std::collections::HashMap;

/// What the resolver found: errors stop a build, warnings are printed.
#[derive(Debug, Default)]
pub struct Findings {
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
}

/// The declared vocabulary of a program: its components, enums and types.
struct Decls<'a> {
    components: HashMap<&'a str, &'a ComponentDecl>,
    /// The file each component is declared in, for a fix that edits its
    /// declaration.
    component_files: HashMap<&'a str, String>,
    enums: HashMap<&'a str, &'a EnumDecl>,
    /// The animations the program declares: cases `animate:` and `exit:`
    /// take beside the built-in ones.
    animations: Vec<&'a str>,
}

impl<'a> Decls<'a> {
    fn of(program: &'a Program, file_of: &dyn Fn(usize) -> String) -> Self {
        let mut components = HashMap::new();
        let mut component_files = HashMap::new();
        let mut enums = HashMap::new();
        let mut animations = Vec::new();
        for (index, decl) in program.declarations.iter().enumerate() {
            match decl {
                Declaration::Component(c) => {
                    components.insert(c.name.as_str(), c);
                    component_files.insert(c.name.as_str(), file_of(index));
                }
                Declaration::Enum(e) => {
                    enums.insert(e.name.as_str(), e);
                }
                Declaration::Animation(a) => animations.push(a.name.as_str()),
                _ => {}
            }
        }
        Self {
            components,
            component_files,
            enums,
            animations,
        }
    }

    /// The cases of the enum a prop of type `ty` accepts, when it is one.
    fn cases_of(&self, ty: &TypeRef) -> Option<Vec<String>> {
        match ty {
            TypeRef::Named(name) => self.enums.get(name.as_str()).map(|e| e.case_names()),
            TypeRef::Optional(inner) => self.cases_of(inner),
            _ => None,
        }
    }
}

// ─── Check ───────────────────────────────────────────────

/// Every element, prop, flag, event, slot and part that does not resolve.
pub fn check(program: &Program, file_of: &dyn Fn(usize) -> String) -> Findings {
    let decls = Decls::of(program, file_of);
    let mut findings = Findings::default();
    for (index, decl) in program.declarations.iter().enumerate() {
        let file = file_of(index);
        let (body, component): (&[Statement], Option<&ComponentDecl>) = match decl {
            Declaration::Page(p) => {
                if let Some(layout) = &p.layout {
                    match decls.components.get(layout.name.as_str()) {
                        None => findings.errors.push(
                            Diagnostic::coded(
                                "E101",
                                format!("`{}` is not a declared component", layout.name),
                                &file,
                                layout.span.line as usize,
                                layout.span.col as usize,
                            )
                            .with_hint("A page's layout is a component with a default slot"),
                        ),
                        Some(c) if !c.slots.iter().any(|s| s.name.is_none()) => {
                            findings.errors.push(
                                Diagnostic::coded("E104",
                                    format!("`{}` declares no default slot, so the page has nowhere to go", layout.name),
                                    &file,
                                    layout.span.line as usize,
                                    layout.span.col as usize,
                                )
                                .with_hint("Add `slot` to the component and place `children` where the page belongs"),
                            );
                        }
                        Some(_) => {}
                    }
                }
                (&p.body, None)
            }
            Declaration::Component(c) => (&c.body, Some(c)),
            Declaration::App(a) => (&a.body, None),
            // An example names the component it shows, which must be one.
            Declaration::Example(e) => {
                if !decls.components.contains_key(e.component.as_str()) {
                    findings.errors.push(
                        Diagnostic::coded(
                            "E101",
                            format!(
                                "`{}` is not a declared component, so this example shows nothing",
                                e.component
                            ),
                            &file,
                            e.span.line as usize,
                            e.span.col as usize,
                        )
                        .with_hint(
                            "`example Name \"…\" { … }` names one of the project's components",
                        ),
                    );
                }
                (&e.body, None)
            }
            Declaration::Store(s) => (&s.body, None),
            Declaration::Theme(_)
            | Declaration::Type(_)
            | Declaration::Enum(_)
            | Declaration::Api(_)
            | Declaration::Middleware(_)
            | Declaration::Script(_)
            | Declaration::Const(_)
            | Declaration::Animation(_)
            | Declaration::Test(_)
            | Declaration::Fake(_)
            | Declaration::Data(_) => continue,
        };
        // What is written at the top of the body, where an element is
        // drawn once, when the page or component is.
        let top = body
            .iter()
            .filter_map(|s| match &s.kind {
                StatementKind::UIElement(el) => Some(el.span.start),
                _ => None,
            })
            .collect();
        let mut cx = Checker {
            decls: &decls,
            file: &file,
            component,
            findings: &mut findings,
            top,
        };
        cx.statements(body);
        if !matches!(decl, Declaration::Store(_)) {
            report_expansion(body, &file, &mut findings);
        }
    }
    findings
}

/// `Its tones are .primary, …; its sizes are .sm, .md, .lg; it also takes
/// .full, .pill; and the animation flags every element takes`.
fn flag_summary(sig: &'static ComponentSig) -> String {
    let own = sig.positional.iter().chain(sig.props.iter());
    let mut groups: Vec<String> = Vec::new();
    let mut switches: Vec<String> = Vec::new();
    for p in own.filter(|p| p.shorthand) {
        match p.ty {
            PropType::Bool => switches.push(format!(".{}", p.name)),
            PropType::Enum(cases) => {
                let words: Vec<String> = cases
                    .iter()
                    .filter(|c| !c.name.is_empty())
                    .map(|c| format!(".{}", c.name))
                    .collect();
                if !words.is_empty() {
                    let plural = if p.name.ends_with('s') {
                        p.name.to_string()
                    } else {
                        format!("{}s", p.name)
                    };
                    groups.push(format!("its {plural} are {}", words.join(", ")));
                }
            }
            _ => {}
        }
    }
    switches.sort();
    switches.dedup();
    let mut parts = groups;
    if !switches.is_empty() {
        let lead = if parts.is_empty() {
            "it takes"
        } else {
            "it also takes"
        };
        parts.push(format!("{lead} {}", switches.join(", ")));
    }
    let universal = UNIVERSAL_PROPS.iter().any(|p| p.shorthand);
    let mut out = match (parts.is_empty(), universal) {
        (true, true) => return "It takes only the animation flags every element takes".to_string(),
        (true, false) => return "It takes no flags".to_string(),
        (false, _) => parts.join("; "),
    };
    if universal {
        out.push_str("; and the animation flags every element takes");
    }
    let mut chars = out.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// The built-ins in `body` drawn as others, expanded on a copy as
/// [`lower`] will expand them: a rewrite the compiler could not read back
/// would leave a piece of the page out, so it is an error here, before
/// anything is built.
fn report_expansion(body: &[Statement], file: &str, findings: &mut Findings) {
    let mut copy = body.to_vec();
    for failure in expand::expand_checked(&mut copy, &mut 0) {
        findings.errors.push(expansion_error(&failure, file));
    }
}

fn expansion_error(failure: &expand::Failure, file: &str) -> Diagnostic {
    Diagnostic::coded(
        "E901",
        format!(
            "the compiler could not read back what it wrote for this `{}`, so part of it would be missing",
            failure.component
        ),
        file,
        failure.span.line as usize,
        failure.span.col as usize,
    )
    .with_hint(format!(
        "This is a bug in WebFluent, not in the program; please report it with this call. It wrote `{}`, and the parser said: {}",
        failure.source.trim(),
        failure.error
    ))
}

struct Checker<'a, 'p> {
    decls: &'a Decls<'p>,
    file: &'a str,
    /// The component whose body is being checked, for `emit`.
    component: Option<&'p ComponentDecl>,
    findings: &'a mut Findings,
    /// Where each element at the top of the body starts.
    top: Vec<u32>,
}

impl Checker<'_, '_> {
    fn error(&mut self, span: Span, code: &'static str, message: String, hint: &str) {
        let d = Diagnostic::coded(
            code,
            message,
            self.file,
            span.line as usize,
            span.col as usize,
        );
        self.findings.errors.push(if hint.is_empty() {
            d
        } else {
            d.with_hint(hint)
        });
    }

    /// A fix for the error just reported.
    fn plan_last_error(&mut self, title: String, plan: crate::diagnostics::fixes::Plan) {
        if let Some(d) = self.findings.errors.pop() {
            self.findings.errors.push(d.with_plan(title, plan));
        }
    }

    /// A fix for the warning just reported.
    fn plan_last_warning(&mut self, title: String, plan: crate::diagnostics::fixes::Plan) {
        if let Some(d) = self.findings.warnings.pop() {
            self.findings.warnings.push(d.with_plan(title, plan));
        }
    }

    /// The nearest of `known` to `wrong`, as a rename fixing the warning
    /// just reported.
    fn plan_nearest(&mut self, wrong: &str, known: &[&str]) {
        if let Some(near) = crate::diagnostics::fixes::nearest(wrong, known.iter().copied()) {
            let near = near.to_string();
            self.plan_last_warning(
                format!("Change to `{near}`"),
                crate::diagnostics::fixes::Plan::Rename {
                    from: wrong.to_string(),
                    to: near,
                },
            );
        }
    }

    fn warning(&mut self, span: Span, code: &'static str, message: String, hint: &str) {
        let d = Diagnostic::coded(
            code,
            message,
            self.file,
            span.line as usize,
            span.col as usize,
        );
        self.findings.warnings.push(if hint.is_empty() {
            d
        } else {
            d.with_hint(hint)
        });
    }

    fn statements(&mut self, stmts: &[Statement]) {
        for stmt in stmts {
            match &stmt.kind {
                StatementKind::UIElement(el) => self.element(el, stmt.span),
                StatementKind::If(i) => {
                    self.statements(&i.then_body);
                    for (_, b) in &i.else_if_branches {
                        self.statements(b);
                    }
                    if let Some(b) = &i.else_body {
                        self.statements(b);
                    }
                }
                StatementKind::For(f) => self.statements(&f.body),
                StatementKind::Show(s) => self.statements(&s.body),
                StatementKind::Match(m) => {
                    let over_resource = m.arms.iter().any(|a| {
                        matches!(
                            a.pattern,
                            ArmPattern::Loading | ArmPattern::Error | ArmPattern::Ready
                        )
                    });
                    let over_enum = m
                        .arms
                        .iter()
                        .any(|a| matches!(a.pattern, ArmPattern::Case(_)));
                    if over_resource && over_enum {
                        self.error(
                            stmt.span,
                            "T11",
                            "6.x's arms (`loading`, `error`, `ready`) and cases (`.case`) cannot share a `match`: a read is matched by its cases, `.loading`, `.failed(e)`, `.loaded(v)`".into(),
                            "",
                        );
                    }
                    for arm in &m.arms {
                        self.statements(&arm.body);
                    }
                }
                StatementKind::Fetch(f) => {
                    for body in [
                        f.loading_block.as_deref(),
                        f.error_block.as_ref().map(|(_, b)| b.as_slice()),
                        f.success_block.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        self.statements(body);
                    }
                }
                StatementKind::Action(a) => self.imperative(&a.body),
                StatementKind::Effect(e) => {
                    self.imperative(&e.body);
                    self.imperative(&e.cleanup);
                }
                StatementKind::Timer(t) => self.imperative(&t.body),
                StatementKind::EventHandler(h) => self.imperative(&h.body),
                _ => {}
            }
        }
    }

    /// `emit` names a declared event of the enclosing component.
    fn imperative(&mut self, stmts: &[Statement]) {
        for stmt in stmts {
            match &stmt.kind {
                StatementKind::Emit(e) => match self.component {
                    Some(c) if c.events.iter().any(|ev| ev.name == e.event) => {}
                    Some(c) => self.error(
                        stmt.span,
                        "E103",
                        format!("`{}` declares no event `{}`", c.name, e.event),
                        &format!(
                            "Declare it at the top of the component: `event {}`",
                            e.event
                        ),
                    ),
                    None => self.error(
                        stmt.span,
                        "E114",
                        "`emit` fires a component's event; a page has none".into(),
                        "",
                    ),
                },
                StatementKind::If(i) => {
                    self.imperative(&i.then_body);
                    for (_, b) in &i.else_if_branches {
                        self.imperative(b);
                    }
                    if let Some(b) = &i.else_body {
                        self.imperative(b);
                    }
                }
                StatementKind::For(f) => self.imperative(&f.body),
                StatementKind::Try(t) => {
                    self.imperative(&t.body);
                    self.imperative(&t.catch_body);
                }
                _ => {}
            }
        }
    }

    fn element(&mut self, el: &UIElement, span: Span) {
        match &el.component {
            ComponentRef::BuiltIn(name) => {
                if let Some(slot) = el.slot_name() {
                    self.slot_use(el, slot, span);
                }
                if let Some(sig) = registry::component(name) {
                    self.builtin(el, sig, span);
                }
            }
            // A part of the project's own component is a component itself.
            ComponentRef::SubComponent(owner, part)
                if self
                    .decls
                    .components
                    .contains_key(format!("{owner}.{part}").as_str()) =>
            {
                let qualified = format!("{owner}.{part}");
                if let Some(decl) = self.decls.components.get(qualified.as_str()) {
                    self.user_component(el, decl, span);
                }
            }
            ComponentRef::SubComponent(owner, part) => {
                if let Some(sig) = registry::part(owner, part) {
                    self.builtin(el, sig, span);
                } else {
                    let mut known: Vec<String> = registry::parts_of(owner)
                        .map(|p| format!("`{owner}.{}`", p.name))
                        .collect();
                    if let Some(decl) = self.decls.components.get(owner.as_str()) {
                        known.extend(decl.parts.iter().map(|p| format!("`{owner}.{p}`")));
                    }
                    let hint = if known.is_empty() {
                        format!("`{owner}` has no parts")
                    } else {
                        format!("{owner} has {}", known.join(", "))
                    };
                    self.error(
                        span,
                        "E103",
                        format!("`{owner}.{part}` is not a part of `{owner}`"),
                        &hint,
                    );
                }
            }
            ComponentRef::UserDefined(name) => {
                if let Some(decl) = self.decls.components.get(name.as_str()) {
                    self.user_component(el, decl, span);
                }
            }
        }
        for handler in &el.events {
            self.imperative(&handler.body);
        }
        self.statements(&el.children);
        for fill in &el.slot_fills {
            self.statements(&fill.body);
        }
    }

    /// A slot used in a component's body: one it declares, handed the
    /// values its declaration names.
    fn slot_use(&mut self, el: &UIElement, slot: &str, span: Span) {
        let Some(component) = self.component else {
            return;
        };
        let declared = component
            .slots
            .iter()
            .find(|s| s.name.as_deref().unwrap_or("children") == slot);
        let Some(decl) = declared else {
            if slot != "children" {
                let names: Vec<String> = component
                    .slots
                    .iter()
                    .map(|s| format!("`{}`", s.name.as_deref().unwrap_or("children")))
                    .collect();
                self.error(
                    span,
                    "E103",
                    format!("`{}` declares no slot `{slot}`", component.name),
                    &if names.is_empty() {
                        format!("Declare it first: `slot {slot}`")
                    } else {
                        format!("It declares {}", names.join(", "))
                    },
                );
            }
            return;
        };
        let handed: Vec<&str> = el
            .args
            .iter()
            .filter_map(|a| match a {
                Arg::Named(k, _) if k != "slot" => Some(k.as_str()),
                _ => None,
            })
            .collect();
        for name in &handed {
            if !decl.params.iter().any(|p| p.name == *name) {
                let params: Vec<String> = decl
                    .params
                    .iter()
                    .map(|p| format!("`{}`", p.name))
                    .collect();
                self.error(
                    span,
                    "E103",
                    format!("`{slot}` hands no `{name}`"),
                    &if params.is_empty() {
                        format!("Declare what it hands over: `slot {slot}({name}: Type)`")
                    } else {
                        format!("It hands {}", params.join(", "))
                    },
                );
            }
        }
        for p in &decl.params {
            if !handed.contains(&p.name.as_str()) {
                self.error(
                    span,
                    "E103",
                    format!("`{slot}` is used without `{}`", p.name),
                    &format!("Write `{slot}({}: value)`", p.name),
                );
            }
        }
    }

    fn builtin(&mut self, el: &UIElement, sig: &'static ComponentSig, span: Span) {
        let name = sig.qualified();
        // A built-in on its way out, said once at its call: its parts are
        // rewritten with it.
        if let Some(dep) = &sig.deprecated
            && sig.owner.is_none()
            && dep.applies(&el.modifiers)
        {
            let top = self.top.contains(&el.span.start);
            let shadowed = deprecated::replacement_component(dep.replacement)
                .is_some_and(|own| self.decls.components.contains_key(own));
            let found = deprecated::finding(sig.name, dep, el, top, shadowed);
            self.warning(span, "V13", found.message, &found.hint);
            if let Some((title, plan)) = found.fix {
                self.plan_last_warning(title, plan);
            }
        }
        for (i, word) in el.modifiers.iter().enumerate() {
            let at = el.modifier_spans.get(i).copied().unwrap_or(span);
            match sig.flag(word) {
                Flag::Bool(_) | Flag::Case(..) => {}
                Flag::Ambiguous(props) => {
                    let options: Vec<String> =
                        props.iter().map(|p| format!("`{p}: .{word}`")).collect();
                    self.error(
                        at,
                        "E103",
                        format!("`.{word}` is ambiguous on {name}"),
                        &format!("Write {}", options.join(" or ")),
                    );
                }
                Flag::Unknown => {
                    // The universal flags are lowered before this runs; a
                    // word that reaches here resolves to nothing.
                    let flags = self.flag_words(sig);
                    let near = crate::diagnostics::fixes::nearest(
                        word,
                        flags.iter().map(|f| f.trim_start_matches('.')),
                    )
                    .map(str::to_string);
                    let hint = match &near {
                        Some(n) => format!("Did you mean `.{n}`? {}", self.flag_hint(sig)),
                        None => self.flag_hint(sig),
                    };
                    self.error(
                        at,
                        "E103",
                        format!("{name} has no flag or enum case `{word}`"),
                        &hint,
                    );
                    if let Some(n) = near
                        && let Some(d) = self.findings.errors.pop()
                    {
                        self.findings.errors.push(d.with_plan(
                            format!("Change to `.{n}`"),
                            crate::diagnostics::fixes::Plan::Rename {
                                from: word.clone(),
                                to: n,
                            },
                        ));
                    }
                }
            }
        }
        for (i, arg) in el.args.iter().enumerate() {
            let at = el.arg_spans.get(i).copied().unwrap_or(span);
            // An icon the runtime does not draw shows its name as text.
            let icon = match arg {
                Arg::Positional(Expr::StringLiteral(s)) if name == "Icon" && i == 0 => Some(s),
                Arg::Named(k, Expr::StringLiteral(s)) if k == "icon" => Some(s),
                _ => None,
            };
            if let Some(icon) = icon
                && !registry::ICONS.contains(&icon.as_str())
            {
                self.warning(
                    at,
                    "V08",
                    format!("`{icon}` is not an icon the runtime draws; it will show as the word"),
                    &format!("The icons: {}", registry::ICONS.join(", ")),
                );
                self.plan_nearest(icon, registry::ICONS);
            }
            match arg {
                Arg::Positional(_) => {
                    if sig.positional.is_none() && i == 0 {
                        // The original grammar passes text positionally to
                        // components that take none; kept as a warning until
                        // every project is migrated.
                        self.warning(
                            at,
                            "C05",
                            format!("{name} takes no positional argument"),
                            "Name it: the registry lists the props it takes",
                        );
                        // Named for it only when the registry leaves one
                        // choice: the one text prop of its own.
                        let text_props: Vec<&str> = sig
                            .props
                            .iter()
                            .filter(|p| p.ty.is_text())
                            .map(|p| p.name)
                            .collect();
                        if let [only] = text_props.as_slice() {
                            self.plan_last_warning(
                                format!("Name it `{only}:`"),
                                crate::diagnostics::fixes::Plan::Insert {
                                    text: format!("{only}: "),
                                },
                            );
                        }
                    }
                }
                Arg::Named(key, value) => {
                    // An `on*` attribute is script written as data: the one
                    // place in the output where a value becomes something
                    // the browser runs. It is never an attribute here.
                    if is_event_attribute(key) {
                        self.error(
                            at,
                            "E106",
                            format!("`{key}` on {name} would put script in an attribute"),
                            &format!(
                                "Write the handler instead: `{name}(…) {{ on {} {{ … }} }}`",
                                key.trim_start_matches("on")
                            ),
                        );
                        continue;
                    }
                    // `style:` would be a `style=` attribute written from a
                    // value — the whole of an element's inline style, which
                    // a value from data can turn into a page-wide overlay.
                    // A style is a `style { }` block, one property at a time.
                    if key.eq_ignore_ascii_case("style") {
                        self.error(
                            at,
                            "E106",
                            format!("`{key}:` on {name} would write a value as the element's whole inline style"),
                            &format!(
                                "Write a style block instead: `{name}(…) {{ style {{ color: {{tone}} }} }}`, one property at a time"
                            ),
                        );
                        continue;
                    }
                    // A literal where the browser will follow it: checked
                    // where it is written, so a `javascript:` URL never
                    // reaches the output. A value only known at run time is
                    // checked by `WF.safeUrl` at the moment it is used.
                    if let Expr::StringLiteral(text) = value
                        && crate::project::url::URL_ATTRS.contains(&key.as_str())
                        && !crate::project::url::is_safe(text)
                        && !(key == "src"
                            && crate::project::url::draws_picture(&name)
                            && crate::project::url::is_picture(text))
                    {
                        self.error(
                            at,
                            "E107",
                            format!(
                                "`{key}` on {name} names the `{}` scheme, which a browser runs",
                                crate::project::url::scheme_of(text).unwrap_or_default()
                            ),
                            "A URL here may be relative, or name http, https, mailto, tel, sms or ftp",
                        );
                    }
                    let Some(prop) = sig.prop(key) else {
                        if !sig.accepts_named(key) {
                            self.warning(
                                at,
                                "C04",
                                format!("{name} has no prop `{key}`; it is written to the element as an attribute"),
                                "A typo here does nothing on screen; check the component's props",
                            );
                            let known: Vec<&str> = sig.all_props().map(|p| p.name).collect();
                            self.plan_nearest(key, &known);
                        }
                        continue;
                    };
                    if let Expr::EnumCase(case) = value {
                        // A declared animation is a case of `animate:` and `exit:`.
                        let own_animation = matches!(key.as_str(), "animate" | "exit")
                            && self.decls.animations.contains(&case.as_str());
                        match prop.ty {
                            _ if own_animation => {}
                            // An option's `value:` may be a case of the enum
                            // its control binds, which the type checker
                            // knows and holds it to.
                            PropType::Ty(spelling) if spelling.contains("Bound") => {}
                            PropType::Enum(cases) if cases.iter().any(|c| c.name == *case) => {}
                            PropType::Enum(cases) => {
                                let mut names: Vec<String> =
                                    cases.iter().map(|c| format!(".{}", c.name)).collect();
                                if matches!(key.as_str(), "animate" | "exit") {
                                    names.extend(
                                        self.decls.animations.iter().map(|a| format!(".{a}")),
                                    );
                                }
                                self.error(
                                    at,
                                    "E103",
                                    format!("`{key}` on {name} has no case `.{case}`"),
                                    &format!("It takes {}", names.join(", ")),
                                );
                            }
                            _ => self.error(
                                at,
                                "E103",
                                format!(
                                    "`{key}` on {name} is not an enum, so `.{case}` means nothing"
                                ),
                                "",
                            ),
                        }
                    }
                }
            }
        }
        // A prop the built-in cannot be placed without — `Portal`'s
        // `into:` — is held to as a component's prop with no default is.
        for prop in sig.props.iter().filter(|p| p.required) {
            let given = el
                .args
                .iter()
                .any(|a| matches!(a, Arg::Named(k, _) if k == prop.name));
            if given {
                continue;
            }
            let mut summary = prop.summary.to_string();
            if let Some(first) = summary.get(..1) {
                summary.replace_range(..1, &first.to_lowercase());
            }
            self.error(
                span,
                "C01",
                format!(
                    "`{name}` is placed without `{}:`, which it needs",
                    prop.name
                ),
                &format!("Pass `{}:` — {summary}", prop.name),
            );
            // Its type's empty value, as a component's missing prop is
            // given one; for `Portal` it is `null`, which keeps the block
            // aside until a node is named.
            self.plan_last_error(
                format!("Pass `{}:`", prop.name),
                crate::diagnostics::fixes::Plan::AddArgument {
                    text: format!("{}: {}", prop.name, prop.empty_value()),
                },
            );
        }
        // `VirtualList { for row in rows by row.id { … } }`: one keyed
        // `for`, or nothing is windowed.
        if sig.name == "VirtualList" {
            let windowed = matches!(
                el.children.as_slice(),
                [only] if matches!(&only.kind, StatementKind::For(f) if f.key.is_some())
            );
            if !windowed {
                self.warning(
                    span,
                    "V12",
                    "This `VirtualList` draws every row: its body is not one keyed `for`".to_string(),
                    "Make its body one `for` with a `by`: `VirtualList(rowHeight: 32) { for row in rows by row.id { … } }`",
                );
            }
        }
        // `Host(tag: "…")`: one of the elements it makes, or it is a `div`.
        if sig.name == "Host"
            && let Some((Expr::StringLiteral(tag), span)) = el
                .args
                .iter()
                .zip(&el.arg_spans)
                .find_map(|(a, s)| match a {
                    Arg::Named(k, v) if k == "tag" => Some((v, *s)),
                    _ => None,
                })
            && !crate::project::builtin::HOST_TAGS.contains(&tag.as_str())
        {
            self.warning(
                span,
                "V10",
                format!("`Host` makes no `{tag}`, so it is a `div`"),
                &format!(
                    "It makes {}",
                    crate::project::builtin::HOST_TAGS
                        .iter()
                        .map(|t| format!("`{t}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        // `Element("tag-name")`: the tag is written out, and is one a
        // browser lets a script define — lower case, with a hyphen.
        if sig.name == "Element" {
            let tag = match el.args.first() {
                Some(Arg::Positional(Expr::StringLiteral(tag))) => Some(tag.as_str()),
                _ => None,
            };
            let valid = tag.is_some_and(|t| {
                t.starts_with(|c: char| c.is_ascii_lowercase())
                    && t.contains('-')
                    && t.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_')
                    })
            });
            if !valid {
                self.error(
                    el.span,
                    "E116",
                    match tag {
                        Some(t) => format!("`{t}` is not a custom element's tag"),
                        None => "`Element` names its tag first, as a string".to_string(),
                    },
                    "A custom element's tag is lower case with a hyphen: `Element(\"stripe-pricing-table\", …)`",
                );
            }
        }
        for handler in &el.events {
            // A custom element fires events of its own naming.
            if !registry::is_dom_event(&handler.event)
                && !sig.events.contains(&handler.event.as_str())
                && sig.name != "Element"
            {
                self.warning(
                    handler.span,
                    "V09",
                    format!("`{}` is not an event {name} fires", handler.event),
                    "A handler names a DOM event (`click`, `input`, `change`, `submit`, `keydown`, `pointerdown`, `scroll`, …) or an event the element declares",
                );
                let known: Vec<&str> = registry::UNIVERSAL_EVENTS
                    .iter()
                    .map(|(e, _)| *e)
                    .chain(sig.events.iter().copied())
                    .collect();
                self.plan_nearest(&handler.event, &known);
            }
        }
        for fill in &el.slot_fills {
            if sig.slots.contains(&fill.name.as_str()) {
                continue;
            }
            let hint = if sig.slots.is_empty() {
                "A built-in's block is its children; named slots belong to components you declare"
                    .to_string()
            } else {
                format!(
                    "It takes {}",
                    sig.slots
                        .iter()
                        .map(|s| format!("`{s} {{ … }}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            self.error(
                fill.span,
                "E103",
                format!("{name} has no slot `{}`", fill.name),
                &hint,
            );
        }
    }

    /// The flags a built-in takes, said briefly: its own, each enum prop's
    /// cases under the prop's name, then its switches; the animation and
    /// speed flags every element takes are named once, not listed.
    fn flag_hint(&self, sig: &'static ComponentSig) -> String {
        flag_summary(sig)
    }

    /// Every flag a built-in takes, `.`-prefixed and sorted.
    fn flag_words(&self, sig: &'static ComponentSig) -> Vec<String> {
        let mut words: Vec<String> = Vec::new();
        for p in sig.all_props() {
            if !p.shorthand {
                continue;
            }
            match p.ty {
                PropType::Bool => words.push(format!(".{}", p.name)),
                PropType::Enum(cases) => {
                    for c in cases {
                        if !c.name.is_empty() {
                            words.push(format!(".{}", c.name));
                        }
                    }
                }
                _ => {}
            }
        }
        words.sort();
        words.dedup();
        words
    }

    fn user_component(&mut self, el: &UIElement, decl: &ComponentDecl, span: Span) {
        let name = &decl.name;
        for (i, word) in el.modifiers.iter().enumerate() {
            let at = el.modifier_spans.get(i).copied().unwrap_or(span);
            let bool_prop = decl
                .props
                .iter()
                .any(|p| p.name == *word && p.prop_type == TypeRef::Bool);
            let case_props: Vec<&str> = decl
                .props
                .iter()
                .filter(|p| {
                    self.decls
                        .cases_of(&p.prop_type)
                        .is_some_and(|c| c.iter().any(|c| c == word))
                })
                .map(|p| p.name.as_str())
                .collect();
            let universal = matches!(
                registry::component("Container").map(|c| c.flag(word)),
                Some(Flag::Case(..) | Flag::Bool(_))
            );
            match (bool_prop, case_props.len()) {
                (true, _) | (false, 1) => {}
                (false, 0) if universal => {}
                (false, 0) => self.error(
                    at,
                    "E103",
                    format!("`{name}` has no flag or enum case `{word}`"),
                    "A flag names a Bool prop, or a case of an enum-typed prop, of the component",
                ),
                (false, _) => {
                    let options: Vec<String> = case_props
                        .iter()
                        .map(|p| format!("`{p}: .{word}`"))
                        .collect();
                    self.error(
                        at,
                        "E103",
                        format!("`.{word}` is ambiguous on `{name}`"),
                        &format!("Write {}", options.join(" or ")),
                    );
                }
            }
        }
        for (i, arg) in el.args.iter().enumerate() {
            let at = el.arg_spans.get(i).copied().unwrap_or(span);
            match arg {
                Arg::Positional(_) => {
                    if !decl.props.iter().any(|p| p.positional) && i == 0 && !decl.props.is_empty()
                    {
                        self.warning(
                            at,
                            "C06",
                            format!(
                                "`{name}` declares no positional prop; the argument binds to `{}`",
                                decl.props[0].name
                            ),
                            &format!(
                                "Mark the prop: `component {name}(_ {}: …)`",
                                decl.props[0].name
                            ),
                        );
                        if let Some(file) = self.decls.component_files.get(name.as_str()) {
                            self.plan_last_warning(
                                format!("Mark `{}` positional in `{name}`", decl.props[0].name),
                                crate::diagnostics::fixes::Plan::InsertIn {
                                    file: file.clone(),
                                    at: decl.props[0].span.start as usize,
                                    text: "_ ".to_string(),
                                },
                            );
                        }
                    }
                }
                Arg::Named(key, value) => {
                    let Some(prop) = decl.props.iter().find(|p| p.name == *key) else {
                        // `aria-*`, `data-*` and the global attributes are
                        // the root element's when no prop takes them.
                        if !key.contains('-')
                            && !registry::UNIVERSAL_PROPS.iter().any(|p| p.name == key)
                            && !crate::registry::browser::is_root_attribute(key)
                        {
                            self.warning(
                                at,
                                "C02",
                                format!("`{name}` declares no prop `{key}`"),
                                "It is passed anyway, but nothing in the component reads it",
                            );
                            let known: Vec<&str> =
                                decl.props.iter().map(|p| p.name.as_str()).collect();
                            self.plan_nearest(key, &known);
                        }
                        continue;
                    };
                    if let Expr::EnumCase(case) = value {
                        match self.decls.cases_of(&prop.prop_type) {
                            Some(cases) if cases.iter().any(|c| c == case) => {}
                            Some(cases) => {
                                let names: Vec<String> =
                                    cases.iter().map(|c| format!(".{c}")).collect();
                                self.error(
                                    at,
                                    "E103",
                                    format!("`{key}` on `{name}` has no case `.{case}`"),
                                    &format!("It takes {}", names.join(", ")),
                                );
                            }
                            None => self.error(
                                at,
                                "E103",
                                format!(
                                    "`{key}` on `{name}` is not an enum, so `.{case}` means nothing"
                                ),
                                "",
                            ),
                        }
                    }
                }
            }
        }
        for handler in &el.events {
            let declared = decl.events.iter().any(|e| e.name == handler.event);
            if !declared && !registry::is_dom_event(&handler.event) {
                let events: Vec<String> = decl
                    .events
                    .iter()
                    .map(|e| format!("`{}`", e.name))
                    .collect();
                self.error(
                    handler.span,
                    "E103",
                    format!("`{name}` declares no event `{}`", handler.event),
                    &if events.is_empty() {
                        "It declares no events".to_string()
                    } else {
                        format!("It declares {}", events.join(", "))
                    },
                );
            }
        }
        // `drag:`, `drop…:` and a gesture's handler the component does not
        // take itself are its root element's, so it needs one root.
        let dragged = el.args.iter().enumerate().find_map(|(i, a)| match a {
            Arg::Named(k, _)
                if crate::registry::browser::DRAG_PROPS.contains(&k.as_str())
                    && !decl.props.iter().any(|p| p.name == *k) =>
            {
                Some((
                    el.arg_spans.get(i).copied().unwrap_or(span),
                    format!("`{k}:`"),
                ))
            }
            _ => None,
        });
        let gesture = || {
            el.events.iter().find_map(|h| {
                (crate::registry::browser::GESTURE_EVENTS.contains(&h.event.as_str())
                    && !decl.events.iter().any(|e| e.name == h.event))
                .then(|| (h.span, format!("`on {}`", h.event)))
            })
        };
        if let Some((at, what)) = dragged.or_else(gesture)
            && let Err(body) = single_root(&self.decls.components, decl, 0)
        {
            self.error(
                at,
                "C07",
                format!("{what} on `{name}` has no element to land on: its body is {body}"),
                &format!(
                    "Wrap what `{name}` draws in one element (a `Stack`, a `Row`), or write {what} inside it"
                ),
            );
        }
        for fill in &el.slot_fills {
            let declared = decl
                .slots
                .iter()
                .find(|s| s.name.as_deref() == Some(fill.name.as_str()));
            if let Some(slot) = declared {
                if fill.params.len() > slot.params.len() {
                    let hint = if slot.params.is_empty() {
                        format!(
                            "`{}` hands nothing over: write `{} {{ … }}`",
                            fill.name, fill.name
                        )
                    } else {
                        format!(
                            "It hands {}",
                            slot.params
                                .iter()
                                .map(|p| format!("`{}`", p.name))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    self.error(
                        fill.span,
                        "T10",
                        format!(
                            "`{}` names {} value{}, but `{}` hands {} over",
                            fill.name,
                            fill.params.len(),
                            if fill.params.len() == 1 { "" } else { "s" },
                            fill.name,
                            slot.params.len()
                        ),
                        &hint,
                    );
                }
            } else {
                let slots: Vec<String> = decl
                    .slots
                    .iter()
                    .filter_map(|s| s.name.as_ref().map(|n| format!("`{n}`")))
                    .collect();
                self.error(
                    fill.span,
                    "E103",
                    format!("`{name}` declares no slot `{}`", fill.name),
                    &if slots.is_empty() {
                        "It declares no named slots".to_string()
                    } else {
                        format!("It declares {}", slots.join(", "))
                    },
                );
            }
        }
    }
}

// ─── Lower ───────────────────────────────────────────────

/// The program with every new-grammar form rewritten into the vocabulary
/// the code generators read.
pub fn lower(mut program: Program) -> Program {
    let owned = Decls::of(&program, &|_| String::new());
    // The lowering needs the declarations while it mutates bodies; take the
    // pieces it reads out first.
    let user: HashMap<String, UserSig> = owned
        .components
        .values()
        .map(|c| {
            (
                c.name.clone(),
                UserSig {
                    props: c.props.iter().map(|p| p.name.clone()).collect(),
                    bool_props: c
                        .props
                        .iter()
                        .filter(|p| p.prop_type == TypeRef::Bool)
                        .map(|p| p.name.clone())
                        .collect(),
                    enum_props: c
                        .props
                        .iter()
                        .filter_map(|p| {
                            owned
                                .cases_of(&p.prop_type)
                                .map(|cases| (p.name.clone(), cases))
                        })
                        .collect(),
                },
            )
        })
        .collect();
    // Which enums carry a payload on some case: their name on a root is
    // the case's, not the whole value.
    let payload_enums: std::collections::HashSet<String> = owned
        .enums
        .values()
        .filter(|e| e.cases.iter().any(|c| !c.fields.is_empty()))
        .map(|e| e.name.clone())
        .collect();
    let enum_names: std::collections::HashSet<String> = owned
        .enums
        .keys()
        .map(std::string::ToString::to_string)
        .collect();
    drop(owned);
    // What a record's construction leaves out: each field's default, and
    // `null` for an optional one, so `Todo(id: "a", title: "b")` carries
    // `done: false` and `note: null` wherever it goes.
    let record_defaults = record_defaults(&program);
    // `Offers()` with nothing given is a record too, when `Offers` is one
    // and no script or constant makes a function of the name.
    let records = Records {
        defaults: &record_defaults,
        bare: bare_records(&program),
        cases: qualified_cases(&program),
    };
    let theme_tokens: std::collections::HashSet<String> = program
        .declarations
        .iter()
        .filter_map(|d| match d {
            Declaration::Theme(t) => Some(t.tokens.iter().map(|tok| tok.name.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    // The built-ins drawn as others (`Callout`, `Stat`, `CopyButton`), in
    // what they are drawn as, before the rest of the lowering reads them.
    let mut expanded = 0;
    for decl in &mut program.declarations {
        let body = match decl {
            Declaration::Page(p) => &mut p.body,
            Declaration::Component(c) => &mut c.body,
            Declaration::App(a) => &mut a.body,
            Declaration::Example(e) => &mut e.body,
            _ => continue,
        };
        expand::expand(body, &mut expanded);
    }
    for decl in &mut program.declarations {
        if let Declaration::Component(c) = decl {
            mark_enum_props(c, &enum_names, &payload_enums);
            // A prop's default is a value like any other: `offers: Offers =
            // Offers()` carries every field.
            for prop in &mut c.props {
                if let Some(default) = &mut prop.default {
                    default.walk_mut(&mut |e| fill_record(e, &records));
                }
            }
        }
        let body = match decl {
            Declaration::Page(p) => &mut p.body,
            Declaration::Component(c) => &mut c.body,
            Declaration::App(a) => &mut a.body,
            Declaration::Store(s) => &mut s.body,
            Declaration::Example(e) => &mut e.body,
            Declaration::Theme(_)
            | Declaration::Type(_)
            | Declaration::Enum(_)
            | Declaration::Api(_)
            | Declaration::Middleware(_)
            | Declaration::Script(_)
            | Declaration::Const(_)
            | Declaration::Animation(_)
            | Declaration::Test(_)
            | Declaration::Fake(_)
            | Declaration::Data(_) => continue,
        };
        lower_statements(body, &user);
        resolve_short_tokens(body, &theme_tokens);
        fill_records(body, &records);
    }
    for decl in &mut program.declarations {
        let value = match decl {
            Declaration::Const(c) => &mut c.value,
            Declaration::Test(t) => {
                fill_records(&mut t.body, &records);
                continue;
            }
            // A fake's answers build records as any value does.
            Declaration::Fake(f) => {
                for a in &mut f.answers {
                    a.body.walk_mut(&mut |e| fill_record(e, &records));
                }
                continue;
            }
            _ => continue,
        };
        value.walk_mut(&mut |e| fill_record(e, &records));
    }
    program
}

/// What the lowering knows of records: what each construction may leave
/// out, and which names `Name()` builds a record by.
struct Records<'a> {
    defaults: &'a HashMap<String, Vec<(String, Expr)>>,
    bare: std::collections::HashSet<String>,
    /// Each declared enum's cases, by the enum's name: `Habitat.reedbed`
    /// is the case `.reedbed`, written with the enum it is of.
    cases: HashMap<String, Vec<String>>,
}

/// The cases of every declared enum no script, constant or store takes the
/// name of, so `Habitat.reedbed` and `Status.failed("x")` are read as the
/// cases they name.
fn qualified_cases(program: &Program) -> HashMap<String, Vec<String>> {
    let taken: std::collections::HashSet<&str> = program
        .declarations
        .iter()
        .flat_map(|d| match d {
            Declaration::Script(s) => s.names.iter().map(|n| n.name.as_str()).collect(),
            Declaration::Const(c) => vec![c.name.as_str()],
            Declaration::Store(s) => vec![s.name.as_str()],
            _ => Vec::new(),
        })
        .collect();
    program
        .declarations
        .iter()
        .filter_map(|d| match d {
            Declaration::Enum(e) if !taken.contains(e.name.as_str()) => Some((
                e.name.clone(),
                e.cases.iter().map(|c| c.name.clone()).collect(),
            )),
            _ => None,
        })
        .collect()
}

/// The records `Name()` builds: every declared one no script or constant
/// makes a function of the same name.
fn bare_records(program: &Program) -> std::collections::HashSet<String> {
    let taken: std::collections::HashSet<&str> = program
        .declarations
        .iter()
        .flat_map(|d| match d {
            Declaration::Script(s) => s.names.iter().map(|n| n.name.as_str()).collect(),
            Declaration::Const(c) => vec![c.name.as_str()],
            _ => Vec::new(),
        })
        .collect();
    program
        .declarations
        .iter()
        .filter_map(|d| match d {
            Declaration::Type(t) if !taken.contains(t.name.as_str()) => Some(t.name.clone()),
            _ => None,
        })
        .collect()
}

/// For each declared record, the fields a construction may leave out and
/// what they hold then, in declaration order.
fn record_defaults(program: &Program) -> HashMap<String, Vec<(String, Expr)>> {
    let types: HashMap<&str, &TypeDecl> = program
        .declarations
        .iter()
        .filter_map(|d| match d {
            Declaration::Type(t) => Some((t.name.as_str(), t)),
            _ => None,
        })
        .collect();
    types
        .values()
        .map(|t| {
            let fields = t.all_fields(&|name| types.get(name).copied());
            let defaults = fields
                .iter()
                .filter_map(|f| match (&f.default, &f.ty) {
                    (Some(d), _) => Some((f.name.clone(), d.clone())),
                    (None, TypeRef::Optional(_)) => Some((f.name.clone(), Expr::Null)),
                    _ => None,
                })
                .collect();
            (t.name.clone(), defaults)
        })
        .collect()
}

fn fill_records(stmts: &mut [Statement], records: &Records<'_>) {
    walk_exprs_mut(stmts, &mut |e| fill_record(e, records));
}

fn fill_record(expr: &mut Expr, records: &Records<'_>) {
    // `Habitat.reedbed`: the case, as `.reedbed` is where a `Habitat` is
    // wanted. `Status.failed("x")`: the case with its payload.
    match expr {
        Expr::PropertyAccess(base, case)
            if matches!(&**base, Expr::Identifier(n)
                if records.cases.get(n).is_some_and(|cs| cs.contains(case))) =>
        {
            *expr = Expr::EnumCase(std::mem::take(case));
            return;
        }
        Expr::MethodCall(base, case, args)
            if matches!(&**base, Expr::Identifier(n)
                if records.cases.get(n).is_some_and(|cs| cs.contains(case))) =>
        {
            *expr = Expr::CaseValue(std::mem::take(case), std::mem::take(args));
            return;
        }
        _ => {}
    }
    if let Expr::FunctionCall(name, args) = expr
        && args.is_empty()
        && records.bare.contains(name)
    {
        *expr = Expr::Record(std::mem::take(name), Vec::new());
    }
    let Expr::Record(name, fields) = expr else {
        return;
    };
    let Some(missing) = records.defaults.get(name) else {
        return;
    };
    for (field, value) in missing {
        if !fields.iter().any(|(k, _)| k == field) {
            fields.push((field.clone(), value.clone()));
        }
    }
}

/// A component's enum props are written to its root element as
/// `data-<prop>="<case>"`, so a stylesheet can select on them
/// (`.wf-card[data-tone="loud"]`), when the root is an element.
fn mark_enum_props(
    c: &mut ComponentDecl,
    enums: &std::collections::HashSet<String>,
    payload_enums: &std::collections::HashSet<String>,
) {
    let marks: Vec<(String, Expr)> = c
        .props
        .iter()
        .filter_map(|p| {
            let named = match &p.prop_type {
                TypeRef::Named(n) => n,
                TypeRef::Optional(inner) => match inner.as_ref() {
                    TypeRef::Named(n) => n,
                    _ => return None,
                },
                _ => return None,
            };
            if !enums.contains(named) {
                return None;
            }
            let value = if payload_enums.contains(named) {
                Expr::MethodCall(
                    Box::new(Expr::Identifier(p.name.clone())),
                    "__case".to_string(),
                    Vec::new(),
                )
            } else {
                Expr::Identifier(p.name.clone())
            };
            Some((format!("data-{}", p.name), value))
        })
        .collect();
    if marks.is_empty() {
        return;
    }
    let Some(first) = c.body.iter_mut().find(|s| {
        !matches!(
            s.kind,
            StatementKind::State(_)
                | StatementKind::Derived(_)
                | StatementKind::Action(_)
                | StatementKind::Effect(_)
                | StatementKind::Use(_)
                | StatementKind::Resource(_)
                | StatementKind::Timer(_)
                | StatementKind::EventHandler(_)
        )
    }) else {
        return;
    };
    if let StatementKind::UIElement(el) = &mut first.kind
        && !matches!(el.component, ComponentRef::UserDefined(_))
        && el.slot_name().is_none()
    {
        for (key, value) in marks {
            if !el
                .args
                .iter()
                .any(|a| matches!(a, Arg::Named(k, _) if *k == key))
            {
                el.args.push(Arg::Named(key, value));
            }
        }
    }
}

/// `$xl` on a padding is the spacing token `$spacing-xl`: a short name in a
/// style value resolves through the property's group, as a bare word did
/// in the original grammar. A name the theme declares stays itself.
fn resolve_short_tokens(stmts: &mut [Statement], theme: &std::collections::HashSet<String>) {
    let declared = |name: &str| theme.contains(name);
    let resolve = |props: &mut Vec<StyleProperty>| {
        for prop in props.iter_mut() {
            let css_prop = crate::registry::style_tokens::canonical_style_prop(&prop.name);
            let full = |name: &str| {
                crate::registry::style_tokens::resolve_short_token(&css_prop, name, &declared)
            };
            match &mut prop.value {
                Expr::Token(name) => {
                    if let Some(f) = full(name) {
                        *name = f;
                    }
                }
                Expr::InterpolatedString(parts) => {
                    for part in parts.iter_mut() {
                        if let StringPart::Expression(Expr::Token(name)) = part
                            && let Some(f) = full(name)
                        {
                            *name = f;
                        }
                    }
                }
                _ => {}
            }
        }
    };
    for_each_style_block(stmts, &mut |block| {
        resolve(&mut block.properties);
        for pseudo in &mut block.pseudo_blocks {
            resolve(&mut pseudo.properties);
        }
        for mq in &mut block.media_queries {
            resolve(&mut mq.properties);
        }
    });
    // A token as a value — `state accent = $primary`, a prop's argument —
    // has no property to resolve it by. A short name only one group of the
    // baseline's has is that group's: `$primary` is
    // `$color-primary`. One several groups could mean (`$md`) stays as
    // written.
    crate::syntax::parser::ast::walk_exprs_mut(stmts, &mut |e| {
        if let Expr::Token(name) = e
            && let Some(full) = value_token(name, &declared)
        {
            *name = full;
        }
    });
}

/// The one declared token a short `name` written as a value can mean.
fn value_token(name: &str, declared: &dyn Fn(&str) -> bool) -> Option<String> {
    use crate::registry::style_tokens::group_suffixes;
    if declared(name) {
        return None;
    }
    let mut found = [
        "color",
        "spacing",
        "font-size",
        "radius",
        "shadow",
        "line-height",
        "transition",
    ]
    .into_iter()
    .filter(|g| group_suffixes(g).contains(&name))
    .map(|g| format!("{g}-{name}"));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Every style block under `stmts`, at any depth.
fn for_each_style_block(stmts: &mut [Statement], f: &mut dyn FnMut(&mut StyleBlock)) {
    for stmt in stmts.iter_mut() {
        match &mut stmt.kind {
            StatementKind::UIElement(el) => {
                if let Some(block) = &mut el.style_block {
                    f(block);
                }
                for_each_style_block(&mut el.children, f);
                for fill in &mut el.slot_fills {
                    for_each_style_block(&mut fill.body, f);
                }
            }
            StatementKind::If(i) => {
                for_each_style_block(&mut i.then_body, f);
                for (_, b) in &mut i.else_if_branches {
                    for_each_style_block(b, f);
                }
                if let Some(b) = &mut i.else_body {
                    for_each_style_block(b, f);
                }
            }
            StatementKind::For(l) => for_each_style_block(&mut l.body, f),
            StatementKind::Show(s) => for_each_style_block(&mut s.body, f),
            StatementKind::Match(m) => {
                for arm in &mut m.arms {
                    for_each_style_block(&mut arm.body, f);
                }
            }
            StatementKind::Fetch(fe) => {
                if let Some(b) = &mut fe.loading_block {
                    for_each_style_block(b, f);
                }
                if let Some((_, b)) = &mut fe.error_block {
                    for_each_style_block(b, f);
                }
                if let Some(b) = &mut fe.success_block {
                    for_each_style_block(b, f);
                }
            }
            _ => {}
        }
    }
}

/// What lowering needs to know about a user component.
struct UserSig {
    /// Every prop it declares: one named like a universal motion prop
    /// (`duration`, `delay`) is the component's own, not motion.
    props: Vec<String>,
    bool_props: Vec<String>,
    enum_props: Vec<(String, Vec<String>)>,
}

/// `on key("ctrl+k") { body }` → `on keydown(e) { if WF.keyIs(e, "ctrl+k") { body } }`:
/// one spelling of a key, matched by the runtime.
fn lower_key_handler(handler: &mut EventHandler) {
    let Some(key) = handler.key.take() else {
        return;
    };
    if handler.event != "key" {
        return;
    }
    let param = handler.param().unwrap_or("_ke").to_string();
    let body = std::mem::take(&mut handler.body);
    handler.event = "keydown".to_string();
    handler.params = vec![param.clone()];
    handler.body = vec![Statement {
        kind: StatementKind::If(IfStmt {
            pattern: None,
            condition: Expr::FunctionCall(
                "WF.keyIs".to_string(),
                vec![Expr::Identifier(param), Expr::StringLiteral(key)],
            ),
            binding: None,
            animate: None,
            animate_span: None,
            then_body: body,
            else_if_branches: Vec::new(),
            else_body: None,
        }),
        span: handler.span,
    }];
}

/// The names of the props `el`'s component declares, when it is the
/// project's own: what a universal prop of the same name gives way to.
fn own_props(el: &UIElement, user: &HashMap<String, UserSig>) -> Vec<String> {
    match &el.component {
        ComponentRef::UserDefined(name) => user.get(name).map_or(Vec::new(), |us| us.props.clone()),
        // A built-in's own prop of the same name — a `Tooltip`'s `delay:` —
        // is its own, not motion.
        ComponentRef::BuiltIn(name) => crate::registry::component(name).map_or(Vec::new(), |sig| {
            sig.props.iter().map(|p| p.name.to_string()).collect()
        }),
        ComponentRef::SubComponent(..) => Vec::new(),
    }
}

fn lower_statements(stmts: &mut [Statement], user: &HashMap<String, UserSig>) {
    for stmt in stmts.iter_mut() {
        match &mut stmt.kind {
            StatementKind::UIElement(el) => lower_element(el, user),
            StatementKind::If(i) => {
                // One config for the whole `if`, read from the first branch
                // that carries motion props; the others give theirs up too.
                lift_animation(&mut i.animate, &mut i.then_body, user);
                for (_, b) in &mut i.else_if_branches {
                    lift_animation(&mut i.animate, b, user);
                }
                if let Some(b) = &mut i.else_body {
                    lift_animation(&mut i.animate, b, user);
                }
                lower_statements(&mut i.then_body, user);
                for (_, b) in &mut i.else_if_branches {
                    lower_statements(b, user);
                }
                if let Some(b) = &mut i.else_body {
                    lower_statements(b, user);
                }
            }
            StatementKind::For(f) => {
                lift_animation(&mut f.animate, &mut f.body, user);
                lower_statements(&mut f.body, user);
            }
            StatementKind::Show(s) => {
                lift_animation(&mut s.animate, &mut s.body, user);
                lower_statements(&mut s.body, user);
            }
            StatementKind::Match(m) => {
                for arm in &mut m.arms {
                    lower_statements(&mut arm.body, user);
                }
            }
            StatementKind::Fetch(f) => {
                if let Some(b) = &mut f.loading_block {
                    lower_statements(b, user);
                }
                if let Some((_, b)) = &mut f.error_block {
                    lower_statements(b, user);
                }
                if let Some(b) = &mut f.success_block {
                    lower_statements(b, user);
                }
            }
            _ => {}
        }
    }
}

/// The universal motion props on a branch's root elements are the branch's
/// animation config — what the runtime's conditional and list rendering
/// play on enter and exit — and come off the elements, as the original
/// grammar's `if …, animate(…)` clause never touched them. An element
/// outside a branch keeps its enter animation as a class, which plays when
/// it is first painted.
fn lift_animation(
    target: &mut Option<AnimateConfig>,
    body: &mut [Statement],
    user: &HashMap<String, UserSig>,
) {
    const MOTION_ARGS: &[&str] = &[
        "animate", "exit", "delay", "stagger", "duration", "speed", "easing",
    ];
    let mut config: Option<AnimateConfig> = None;
    for stmt in body.iter_mut() {
        let StatementKind::UIElement(el) = &mut stmt.kind else {
            continue;
        };
        let own = own_props(el, user);
        let is_motion_word = |m: &str| {
            !own.iter().any(|p| p == m)
                && (crate::project::themes::prune::ANIMATIONS.contains(&m)
                    || matches!(m, "fast" | "slow"))
        };
        let named = |key: &str| {
            if own.iter().any(|p| p == key) {
                return None;
            }
            el.args.iter().find_map(|a| match a {
                Arg::Named(k, Expr::StringLiteral(v)) if k == key => Some(v.clone()),
                Arg::Named(k, Expr::EnumCase(v)) if k == key => Some(v.clone()),
                _ => None,
            })
        };
        let enter = el
            .modifiers
            .iter()
            .find(|m| crate::project::themes::prune::ANIMATIONS.contains(&m.as_str()))
            .cloned()
            .or_else(|| named("animate"));
        let speed = el
            .modifiers
            .iter()
            .find(|m| matches!(m.as_str(), "fast" | "slow"))
            .cloned()
            .or_else(|| named("speed"));
        let exit = named("exit");
        let delay = named("delay");
        let stagger = named("stagger");
        let easing = named("easing").map(|e| crate::project::builtin::easing_css(&e).to_string());
        let duration = named("duration").or_else(|| match speed.as_deref() {
            Some("fast") => Some("150ms".to_string()),
            Some("slow") => Some("500ms".to_string()),
            _ => None,
        });
        let has_motion = enter.is_some()
            || exit.is_some()
            || delay.is_some()
            || stagger.is_some()
            || duration.is_some();
        if !has_motion {
            continue;
        }
        if config.is_none() {
            config = Some(AnimateConfig {
                enter: enter.unwrap_or_else(|| "fadeIn".to_string()),
                exit,
                duration,
                delay,
                stagger,
                easing,
            });
        }
        // Off the element: the branch plays them.
        let keep: Vec<bool> = el.modifiers.iter().map(|m| !is_motion_word(m)).collect();
        retain_by(&mut el.modifiers, &keep);
        retain_by(&mut el.modifier_spans, &keep);
        let keep: Vec<bool> = el
            .args
            .iter()
            .map(|a| {
                !matches!(a, Arg::Named(k, _)
                    if MOTION_ARGS.contains(&k.as_str()) && !own.iter().any(|p| p == k))
            })
            .collect();
        retain_by(&mut el.args, &keep);
        retain_by(&mut el.arg_spans, &keep);
    }
    if target.is_none() {
        *target = config;
    }
}

/// Keep the items of `items` whose flag in `keep` is set; a list of spans
/// shorter than its items (a node built by hand) is left alone.
fn retain_by<T>(items: &mut Vec<T>, keep: &[bool]) {
    if items.len() != keep.len() {
        return;
    }
    let mut i = 0;
    items.retain(|_| {
        let k = keep[i];
        i += 1;
        k
    });
}

fn lower_element(el: &mut UIElement, user: &HashMap<String, UserSig>) {
    // `on key("ctrl+k") { … }` is a keydown that runs when the key matches.
    for handler in &mut el.events {
        lower_key_handler(handler);
    }
    // A part of the project's own component is the component `Owner.Part`.
    if let ComponentRef::SubComponent(owner, part) = &el.component
        && user.contains_key(&format!("{owner}.{part}"))
    {
        el.component = ComponentRef::UserDefined(format!("{owner}.{part}"));
    }
    // Parts spelled the new way resolve to the names the generators know.
    if let ComponentRef::SubComponent(owner, part) = &el.component
        && let Some(sig) = registry::part(owner, part)
    {
        el.component = match sig.ir {
            registry::Ir::BuiltIn(name) => ComponentRef::BuiltIn(name.to_string()),
            registry::Ir::Sub(o, p) => ComponentRef::SubComponent(o.to_string(), p.to_string()),
        };
    }

    let sig = match &el.component {
        ComponentRef::BuiltIn(name) => registry::component(name),
        ComponentRef::SubComponent(owner, part) => registry::part(owner, part),
        ComponentRef::UserDefined(_) => None,
    };

    // Off a branch, an exit, a delay or a duration is the element's own:
    // written as `data-wf-*` markers the runtime reads when the element
    // leaves or first animates in. A stagger belongs to a list and means
    // nothing here.
    let user_component = matches!(el.component, ComponentRef::UserDefined(_));
    let own = own_props(el, user);
    // The Router's `duration` times its route transition, not a marker.
    let router = matches!(&el.component, ComponentRef::BuiltIn(n) if n == "Router");
    for arg in &mut el.args {
        if !router
            && let Arg::Named(k, v) = arg
            && !own.iter().any(|p| p == k)
            && (matches!(k.as_str(), "exit" | "delay" | "duration" | "easing")
                || (user_component && matches!(k.as_str(), "animate" | "speed")))
        {
            let value = match v {
                Expr::EnumCase(c) | Expr::StringLiteral(c) => Expr::StringLiteral(c.clone()),
                other => other.clone(),
            };
            // A speed is a duration; an easing name is its timing function.
            let (key, value) = match (k.as_str(), &value) {
                ("speed", Expr::StringLiteral(s)) => (
                    "duration".to_string(),
                    Expr::StringLiteral(
                        match s.as_str() {
                            "fast" => "150ms",
                            "slow" => "500ms",
                            _ => "300ms",
                        }
                        .to_string(),
                    ),
                ),
                ("easing", Expr::StringLiteral(e)) => (
                    k.clone(),
                    Expr::StringLiteral(crate::project::builtin::easing_css(e).to_string()),
                ),
                _ => (k.clone(), value),
            };
            *arg = Arg::Named(format!("data-wf-{key}"), value);
        }
    }
    let keep: Vec<bool> = el
        .args
        .iter()
        .map(|a| !matches!(a, Arg::Named(k, _) if k == "stagger" && !own.iter().any(|p| p == k)))
        .collect();
    retain_by(&mut el.args, &keep);
    retain_by(&mut el.arg_spans, &keep);

    match (&el.component, sig) {
        (ComponentRef::UserDefined(name), _) => {
            if let Some(us) = user.get(name) {
                lower_user_flags(el, us);
            }
        }
        (_, Some(sig)) => lower_builtin(el, sig),
        _ => {}
    }
    lower_enter_view(el);
    lower_opener(el);
    lower_mount_timing(el);
    lower_action_shorthand(el);

    lower_statements(&mut el.children, user);
    for fill in &mut el.slot_fills {
        lower_statements(&mut fill.body, user);
    }
}

/// A link that opens elsewhere hands the page it opens a handle on this
/// one — `window.opener`, which can navigate it away to anywhere. Nothing
/// wants that, so a `target:` brings `rel="noopener noreferrer"` with it
/// unless the author wrote a `rel` of their own.
fn lower_opener(el: &mut UIElement) {
    let named = |key: &str| {
        el.args
            .iter()
            .any(|a| matches!(a, Arg::Named(k, _) if k == key))
    };
    if !named("target") || named("rel") || !(named("href") || named("to")) {
        return;
    }
    let span = el.arg_spans.last().copied().unwrap_or(el.span);
    el.args.push(Arg::Named(
        "rel".to_string(),
        Expr::StringLiteral("noopener noreferrer".to_string()),
    ));
    el.arg_spans.push(span);
}

/// An enter animation an element plays where it stands is a stylesheet
/// rule — a class — and its timing has to be one too, or `sequence`'s
/// delays and a `duration:` beside a `.fadeIn` would be markers nothing
/// reads until JavaScript has run. Written as style properties they are
/// in the static paint, which is where the animation starts.
fn lower_mount_timing(el: &mut UIElement) {
    let plays_here = el
        .modifiers
        .iter()
        .any(|m| crate::project::themes::prune::ANIMATIONS.contains(&m.as_str()))
        || el
            .args
            .iter()
            .any(|a| matches!(a, Arg::Named(k, _) if k == "data-wf-animate"));
    if !plays_here {
        return;
    }
    let mut added: Vec<StyleProperty> = Vec::new();
    for arg in &el.args {
        let Arg::Named(key, Expr::StringLiteral(value)) = arg else {
            continue;
        };
        let property = match key.as_str() {
            "data-wf-delay" => "animation-delay",
            "data-wf-duration" => "animation-duration",
            "data-wf-easing" => "animation-timing-function",
            _ => continue,
        };
        added.push(StyleProperty {
            name: property.to_string(),
            value: Expr::StringLiteral(value.clone()),
            span: el.span,
            value_span: el.span,
        });
    }
    if added.is_empty() {
        return;
    }
    let block = el.style_block.get_or_insert_with(|| StyleBlock {
        properties: Vec::new(),
        media_queries: Vec::new(),
        pseudo_blocks: Vec::new(),
        body_span: el.span,
    });
    // What the author wrote themselves stays: this only fills the gaps.
    for property in added {
        if !block.properties.iter().any(|p| p.name == property.name) {
            block.properties.push(property);
        }
    }
}

/// An element that waits to be scrolled to does not carry its animation as
/// a class: the class plays at the first paint, which is the one moment
/// `on: .enterView` says it should not. The name moves to `data-wf-enter`,
/// where `WF.onEnterView` reads it and nothing else does.
fn lower_enter_view(el: &mut UIElement) {
    let waits = el.args.iter().any(|a| {
        matches!(a, Arg::Named(k, Expr::EnumCase(c) | Expr::StringLiteral(c))
            if k == "on" && c == "enterView")
    }) || el.modifiers.iter().any(|m| m == "enterView");
    if !waits {
        return;
    }
    let mut enter: Option<String> = None;
    let keep: Vec<bool> = el
        .modifiers
        .iter()
        .map(|m| {
            if enter.is_none() && crate::project::themes::prune::ANIMATIONS.contains(&m.as_str()) {
                enter = Some(m.clone());
                return false;
            }
            true
        })
        .collect();
    retain_by(&mut el.modifiers, &keep);
    retain_by(&mut el.modifier_spans, &keep);
    let keep: Vec<bool> = el
        .args
        .iter()
        .map(|a| match a {
            Arg::Named(k, Expr::EnumCase(c) | Expr::StringLiteral(c))
                if k == "animate" || k == "data-wf-animate" =>
            {
                if enter.is_none() {
                    enter = Some(c.clone());
                }
                false
            }
            _ => true,
        })
        .collect();
    retain_by(&mut el.args, &keep);
    retain_by(&mut el.arg_spans, &keep);
    if let Some(name) = enter {
        let span = el.arg_spans.last().copied().unwrap_or_default();
        el.args.push(Arg::Named(
            "data-wf-enter".to_string(),
            Expr::StringLiteral(name),
        ));
        el.arg_spans.push(span);
    }
}

/// The original grammar's click shorthand — a Button's, an `IconButton`'s or
/// a user component's block of action statements — spelled out as the
/// `on click { … }` handler it always was, so one emitter serves both
/// grammars. A Button's block may mix content with its actions; a user
/// component's block is a handler only when it holds nothing else,
/// because otherwise it fills the default slot.
fn lower_action_shorthand(el: &mut UIElement) {
    if !el.events.is_empty() || el.children.is_empty() {
        return;
    }
    let mixed = match &el.component {
        ComponentRef::BuiltIn(name) => matches!(name.as_str(), "Button" | "IconButton"),
        ComponentRef::UserDefined(_) => false,
        ComponentRef::SubComponent(..) => return,
    };
    if !mixed && !el.children.iter().all(is_action_statement) {
        return;
    }
    let (actions, content): (Vec<Statement>, Vec<Statement>) = std::mem::take(&mut el.children)
        .into_iter()
        .partition(is_action_statement);
    el.children = content;
    if actions.is_empty() {
        return;
    }
    let span = Span {
        start: actions[0].span.start,
        end: actions[actions.len() - 1].span.end,
        ..actions[0].span
    };
    el.events.push(EventHandler {
        pace: None,
        event: "click".to_string(),
        params: Vec::new(),
        key: None,
        body: actions,
        span,
    });
}

/// Whether a statement does something rather than shows something.
fn is_action_statement(stmt: &Statement) -> bool {
    match &stmt.kind {
        StatementKind::Assignment(_)
        | StatementKind::MethodCall(_)
        | StatementKind::Navigate(_)
        | StatementKind::Log(_)
        | StatementKind::Emit(_)
        | StatementKind::ExprStatement(_) => true,
        // A branch of nothing but actions is a guard on them, not a
        // conditional render.
        StatementKind::If(i) => {
            let all = |b: &[Statement]| !b.is_empty() && b.iter().all(is_action_statement);
            all(&i.then_body)
                && i.else_if_branches.iter().all(|(_, b)| all(b))
                && i.else_body.as_deref().is_none_or(all)
        }
        _ => false,
    }
}

/// Whether `key` is an `on*` attribute — the shape of every inline
/// handler a browser accepts, including the ones that do not exist yet.
fn is_event_attribute(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.len() > 2
        && lower.starts_with("on")
        && lower[2..].chars().all(|c| c.is_ascii_alphabetic())
        // `once:` is a word, not a handler; so is `only`.
        && !matches!(lower.as_str(), "once" | "only" | "onto")
}

fn lower_builtin(el: &mut UIElement, sig: &'static ComponentSig) {
    // Named enum cases first — arguments precede flags in the source, and
    // the class order follows the source as it always did — then flags.
    let mut modifiers = Vec::new();
    let mut modifier_spans = Vec::new();
    let mut kept_args = Vec::new();
    let mut kept_spans = Vec::new();
    let mut conditional_classes: Vec<(Expr, Span)> = Vec::new();
    let arg_spans: Vec<Span> = (0..el.args.len())
        .map(|i| el.arg_spans.get(i).copied().unwrap_or_default())
        .collect();
    for (arg, span) in std::mem::take(&mut el.args).into_iter().zip(arg_spans) {
        match &arg {
            Arg::Named(key, Expr::EnumCase(case)) => {
                if let Some(prop) = sig.prop(key)
                    && let PropType::Enum(cases) = prop.ty
                    && let Some(c) = cases.iter().find(|c| c.name == *case)
                {
                    if !c.legacy.is_empty() {
                        modifiers.push(c.legacy.to_string());
                        modifier_spans.push(span);
                        continue;
                    }
                    if prop.sink == Sink::Class {
                        continue; // a default
                    }
                    kept_args.push(Arg::Named(
                        key.clone(),
                        Expr::StringLiteral(c.name.to_string()),
                    ));
                    kept_spans.push(span);
                    continue;
                }
                // `animate: .Drop`, the project's own animation: the class its
                // `animation Drop { … }` rule plays, as a built-in's is. (Only
                // a declared animation passes the checks as a case it is not.)
                if key == "animate" && sig.prop(key).is_some() {
                    conditional_classes
                        .push((Expr::StringLiteral(format!("wf-animate-{case}")), span));
                    continue;
                }
                kept_args.push(Arg::Named(key.clone(), Expr::StringLiteral(case.clone())));
                kept_spans.push(span);
            }
            // `outlined: true` is the flag; `outlined: theme != "light"` is
            // the flag's class while the condition holds — a class map, so
            // it follows the state rather than landing as an attribute.
            Arg::Named(key, value)
                if sig.prop(key).is_some_and(|p| {
                    p.ty == PropType::Bool && matches!(p.legacy, Legacy::Modifier(_))
                }) =>
            {
                let Some(Legacy::Modifier(word)) = sig.prop(key).map(|p| p.legacy) else {
                    unreachable!("matched above")
                };
                match value {
                    Expr::BoolLiteral(true) => {
                        modifiers.push(word.to_string());
                        modifier_spans.push(span);
                    }
                    Expr::BoolLiteral(false) => {}
                    _ => {
                        let base = match sig.ir {
                            registry::Ir::BuiltIn(name) => {
                                crate::project::builtin::builtin_to_html(name).1
                            }
                            registry::Ir::Sub(..) => "",
                        };
                        let class = crate::project::builtin::modifier_to_class(base, word);
                        if class.is_empty() {
                            continue;
                        }
                        // Quoted, as a hyphenated key is written.
                        let entry = Expr::MapLiteral(vec![(format!("\"{class}\""), value.clone())]);
                        conditional_classes.push((entry, span));
                    }
                }
            }
            _ => {
                kept_args.push(arg);
                kept_spans.push(span);
            }
        }
    }
    // A flag's class that follows a condition, or a project animation's,
    // joins whatever `class:` says.
    for (entry, span) in conditional_classes {
        if let Some(Arg::Named(_, existing)) = kept_args
            .iter_mut()
            .find(|a| matches!(a, Arg::Named(k, _) if k == "class"))
        {
            let before = std::mem::replace(existing, Expr::Null);
            *existing = match before {
                Expr::ListLiteral(mut items) => {
                    items.push(entry);
                    Expr::ListLiteral(items)
                }
                other => Expr::ListLiteral(vec![other, entry]),
            };
        } else {
            kept_args.push(Arg::Named("class".to_string(), entry));
            kept_spans.push(span);
        }
    }

    // Flags → legacy modifier words, or attribute arguments.
    for (i, word) in el.modifiers.iter().enumerate() {
        let span = el.modifier_spans.get(i).copied().unwrap_or_default();
        match sig.flag(word) {
            Flag::Bool(p) => match p.legacy {
                Legacy::Modifier(w) => {
                    modifiers.push(w.to_string());
                    modifier_spans.push(span);
                }
                Legacy::Attr => {
                    kept_args.push(Arg::Named(p.name.to_string(), Expr::BoolLiteral(true)));
                    kept_spans.push(span);
                }
            },
            Flag::Case(p, c) => {
                if !c.legacy.is_empty() {
                    modifiers.push(c.legacy.to_string());
                    modifier_spans.push(span);
                } else if p.sink != Sink::Class {
                    kept_args.push(Arg::Named(
                        p.name.to_string(),
                        Expr::StringLiteral(c.name.to_string()),
                    ));
                    kept_spans.push(span);
                }
                // A class-sink case with no legacy word is a default: nothing.
            }
            Flag::Ambiguous(_) | Flag::Unknown => {
                modifiers.push(word.clone());
                modifier_spans.push(span);
            }
        }
    }
    el.modifiers = modifiers;
    el.modifier_spans = modifier_spans;
    el.args = kept_args;
    el.arg_spans = kept_spans;
}

fn lower_user_flags(el: &mut UIElement, us: &UserSig) {
    let mut modifiers = Vec::new();
    let mut modifier_spans = Vec::new();
    for (i, word) in el.modifiers.iter().enumerate() {
        let span = el.modifier_spans.get(i).copied().unwrap_or_default();
        if us.bool_props.contains(word) {
            el.args
                .push(Arg::Named(word.clone(), Expr::BoolLiteral(true)));
            el.arg_spans.push(span);
            continue;
        }
        let hits: Vec<&String> = us
            .enum_props
            .iter()
            .filter(|(_, cases)| cases.contains(word))
            .map(|(p, _)| p)
            .collect();
        if hits.len() == 1 {
            el.args
                .push(Arg::Named(hits[0].clone(), Expr::EnumCase(word.clone())));
            el.arg_spans.push(span);
            continue;
        }
        // A universal flag — an enter animation, a speed — is a motion
        // marker on the component's root; the rest are errors the check
        // reported, kept as words.
        if crate::project::themes::prune::ANIMATIONS.contains(&word.as_str()) {
            el.args.push(Arg::Named(
                "data-wf-animate".to_string(),
                Expr::StringLiteral(word.clone()),
            ));
            el.arg_spans.push(span);
            continue;
        }
        if let Some(ms) = match word.as_str() {
            "fast" => Some("150ms"),
            "slow" => Some("500ms"),
            _ => None,
        } {
            el.args.push(Arg::Named(
                "data-wf-duration".to_string(),
                Expr::StringLiteral(ms.to_string()),
            ));
            el.arg_spans.push(span);
            continue;
        }
        modifiers.push(word.clone());
        modifier_spans.push(span);
    }
    el.modifiers = modifiers;
    el.modifier_spans = modifier_spans;
}

/// Whether a component draws one element, which what is written on its call
/// lands on; when it does not, what its body is instead. A component whose
/// one element is another component's call draws that component's root.
fn single_root(
    components: &HashMap<&str, &ComponentDecl>,
    decl: &ComponentDecl,
    depth: usize,
) -> Result<(), &'static str> {
    let mut drawn = decl.body.iter().filter(|s| {
        matches!(
            s.kind,
            StatementKind::UIElement(_)
                | StatementKind::If(_)
                | StatementKind::For(_)
                | StatementKind::Show(_)
                | StatementKind::Match(_)
        )
    });
    let first = match (drawn.next(), drawn.next()) {
        (Some(first), None) => first,
        (None, _) => return Err("no element"),
        (Some(_), Some(_)) => return Err("several elements"),
    };
    match &first.kind {
        StatementKind::UIElement(el) => match &el.component {
            ComponentRef::UserDefined(inner) if depth < 16 => {
                match components.get(inner.as_str()) {
                    Some(inner) => single_root(components, inner, depth + 1),
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        },
        StatementKind::If(_) => Err("an `if`"),
        StatementKind::For(_) => Err("a `for`"),
        StatementKind::Show(_) => Err("a `show`"),
        _ => Err("a `match`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parser::v2::parse_v2;

    fn checked(src: &str) -> Findings {
        let program = parse_v2(src, "<t>").expect("parse");
        check(&program, &|_| "<t>".to_string())
    }

    fn lowered(src: &str) -> Program {
        lower(parse_v2(src, "<t>").expect("parse"))
    }

    fn first_element(program: &Program) -> &UIElement {
        for decl in &program.declarations {
            if let Declaration::Page(p) = decl
                && let Some(Statement {
                    kind: StatementKind::UIElement(el),
                    ..
                }) = p.body.first()
            {
                return el;
            }
        }
        panic!("no element")
    }

    #[test]
    fn flags_lower_to_the_words_the_generators_read() {
        let p = lowered("page P(path: \"/\") { Button(\"x\").primary.lg.outlined.disabled }");
        let el = first_element(&p);
        assert_eq!(el.modifiers, vec!["primary", "large", "outlined"]);
        assert!(matches!(&el.args[1], Arg::Named(k, Expr::BoolLiteral(true)) if k == "disabled"));
        let p = lowered("page P(path: \"/\") { Heading(\"x\", level: .h1, align: .center) }");
        let el = first_element(&p);
        assert_eq!(el.modifiers, vec!["h1", "center"]);
        assert_eq!(el.args.len(), 1, "{:?}", el.args);
        let p = lowered("page P(path: \"/\") { Row(gap: .md, align: .center) { } }");
        let el = first_element(&p);
        assert!(
            matches!(&el.args[0], Arg::Named(k, Expr::StringLiteral(v)) if k == "gap" && v == "md")
        );
        assert_eq!(el.modifiers, [] as [String; 0]);
        let p = lowered("page P(path: \"/\") { Spacer.lg }");
        assert_eq!(first_element(&p).modifiers, vec!["lg"]);
        let p = lowered("page P(path: \"/\") { Input(bind: x).email }");
        assert_eq!(first_element(&p).modifiers, vec!["email"]);
    }

    #[test]
    fn parts_lower_to_their_ir_and_a_link_flag_to_its_argument() {
        let p = lowered("page P(path: \"/\") { Table.Row { Table.Cell(\"x\").header } }");
        let el = first_element(&p);
        assert!(matches!(&el.component, ComponentRef::BuiltIn(n) if n == "Trow"));
        let StatementKind::UIElement(cell) = &el.children[0].kind else {
            panic!()
        };
        assert!(matches!(&cell.component, ComponentRef::BuiltIn(n) if n == "Tcell"));
        assert_eq!(cell.modifiers, vec!["header"]);
        let p = lowered("page P(path: \"/\") { Link(\"Docs\", to: \"/docs\").prefix }");
        let el = first_element(&p);
        assert!(
            matches!(&el.args[2], Arg::Named(k, Expr::StringLiteral(v)) if k == "active" && v == "prefix")
        );
    }

    #[test]
    fn user_component_flags_become_props_and_motion_lifts_to_the_branch() {
        let src = "enum Tone { calm, loud }\ncomponent Pill(_ label: String, tone: Tone = .calm, removable: Bool = false) { Text(label) }\npage P(path: \"/\") { if open { Pill(\"x\", exit: .fadeOut, stagger: \"50ms\").loud.removable.fadeIn } }";
        let p = lowered(src);
        let Declaration::Page(page) = &p.declarations[2] else {
            panic!()
        };
        let StatementKind::If(i) = &page.body[0].kind else {
            panic!()
        };
        let anim = i.animate.as_ref().expect("lifted");
        assert_eq!(anim.enter, "fadeIn");
        assert_eq!(anim.exit.as_deref(), Some("fadeOut"));
        assert_eq!(anim.stagger.as_deref(), Some("50ms"));
        let StatementKind::UIElement(chip) = &i.then_body[0].kind else {
            panic!()
        };
        // The branch plays the enter animation; the element keeps no class.
        assert!(chip.modifiers.is_empty(), "{:?}", chip.modifiers);
        assert!(
            chip.args.iter().any(
                |a| matches!(a, Arg::Named(k, Expr::EnumCase(c)) if k == "tone" && c == "loud")
            )
        );
        assert!(
            chip.args
                .iter()
                .any(|a| matches!(a, Arg::Named(k, Expr::BoolLiteral(true)) if k == "removable"))
        );
        assert!(
            !chip
                .args
                .iter()
                .any(|a| matches!(a, Arg::Named(k, _) if k == "exit"))
        );
    }

    #[test]
    fn the_check_names_what_does_not_resolve() {
        let f = checked(
            "page P(path: \"/\") { Button(\"x\").huge  Row.center { }  Card.Nope { }  Button(\"y\", tone: .purple) }",
        );
        let messages: Vec<String> = f
            .errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            messages[0].contains("no flag or enum case `huge`") && messages[0].contains(".primary"),
            "{messages:?}"
        );
        assert!(
            messages[1].contains("`.center` is ambiguous")
                && messages[1].contains("`align: .center`"),
            "{messages:?}"
        );
        assert!(
            messages[2].contains("`Card.Nope` is not a part"),
            "{messages:?}"
        );
        assert!(
            messages[3].contains("has no case `.purple`"),
            "{messages:?}"
        );
        assert_eq!(f.errors.len(), 4, "{messages:?}");
    }

    #[test]
    fn a_declared_animation_is_a_case_of_animate_and_exit() {
        let src = "animation Pulse { from { opacity: 1 } to { opacity: 0 } }\npage P(path: \"/\") { Card(animate: .Pulse, exit: .Pulse) { Text(\"x\") }  Card(animate: .Wobble) { Text(\"y\") } }";
        let f = checked(src);
        let messages: Vec<String> = f
            .errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains("`animate` on Card has no case `.Wobble`")
                && messages[0].contains(".Pulse"),
            "{messages:?}"
        );
    }

    #[test]
    fn a_part_is_a_component_of_its_owner() {
        let src = "component Panel(_ title: String) { part Header(_ text: String) { Text(text) }  Text(title)  children }\npage P(path: \"/\") { Panel(\"p\") { Panel.Header(\"h\")  Panel.Header(\"h\", extra: 1)  Panel.Nope } }";
        let f = checked(src);
        let messages: Vec<String> = f
            .errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`Panel.Nope` is not a part of `Panel`")
                    && m.contains("`Panel.Header`")),
            "{messages:?}"
        );
        assert_eq!(f.errors.len(), 1, "{messages:?}");
        let warnings: Vec<String> = f
            .warnings
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|m| m.contains("`Panel.Header` declares no prop `extra`")),
            "{warnings:?}"
        );
        let src = "component Panel { part Header { part Deep { Text(\"x\") } } }";
        let err = parse_v2(src, "<t>")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("a part declares no parts of its own"), "{err}");
    }

    #[test]
    fn a_scoped_slot_hands_over_what_it_declares() {
        let src = "component Rows(items: [Any]) { slot row(item: Any, index: Number)  slot empty  for it, i in items { row(item: it, index: i) }  row(item: 1)  row(item: 1, index: 2, extra: 3)  gone(item: 1) }\npage P(path: \"/\") {  Rows(items: [1]) { row(n, i) { Text(\"{i}: {n}\") } }   Rows(items: [1]) { row(a, b, c) { Text(a) }  empty(x) { Text(x) } } }";
        let f = checked(src);
        let messages: Vec<String> = f
            .errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        for expected in [
            "`row` is used without `index`",
            "`row` hands no `extra`",
            "`Rows` declares no slot `gone`",
            "`row` names 3 values, but `row` hands 2 over",
            "`empty` names 1 value, but `empty` hands 0 over",
        ] {
            assert!(
                messages.iter().any(|m| m.contains(expected)),
                "{expected} in {messages:?}"
            );
        }
        assert_eq!(f.errors.len(), 5, "{messages:?}");
    }

    #[test]
    fn events_slots_and_layouts_are_checked_against_the_declaration() {
        let src = "component Entry(_ label: String) { event pick  slot trailing  Button(label) { on click { emit pick } }  Button(\"y\") { on click { emit nope } } }\npage P(path: \"/\", layout: Shell) { Entry(\"x\") { on chosen { go() }  on pick { go() }  side { Text(\"s\") } } }";
        let f = checked(src);
        let messages: Vec<String> = f
            .errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("declares no event `nope`")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`Shell` is not a declared component")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("declares no event `chosen`")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("declares no slot `side`")),
            "{messages:?}"
        );
        assert_eq!(f.errors.len(), 4, "{messages:?}");
    }

    #[test]
    fn an_icon_the_runtime_does_not_draw_is_a_warning() {
        let f = checked(
            "page P(path: \"/\") { Icon(\"rocket\")  Icon(\"home\")  IconButton(icon: \"cog\", label: \"x\")  Sidebar { Sidebar.Item(to: \"/\", icon: \"settings\") { Text(\"s\") } } }",
        );
        let messages: Vec<String> = f.warnings.iter().map(|w| w.message.clone()).collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[0].contains("`rocket` is not an icon"),
            "{messages:?}"
        );
        assert!(messages[1].contains("`cog` is not an icon"), "{messages:?}");
    }

    #[test]
    fn a_record_construction_carries_the_fields_it_left_out() {
        let p = lowered(
            "type Base { id: String, note: String? }\ntype Todo = Base { title: String, done: Bool = false, tone: String = \"calm\" }\nconst T = Todo(id: \"a\", title: \"x\", tone: \"loud\")\npage P(path: \"/\") { state t = Todo(id: \"b\", title: \"y\")\n Text(t.title) { on click { log(Todo(id: \"c\", title: \"z\", done: true)) } } }",
        );
        let fields = |e: &Expr| -> Vec<String> {
            let Expr::Record(_, f) = e else {
                panic!("{e:?}")
            };
            f.iter().map(|(k, v)| format!("{k}={v:?}")).collect()
        };
        let Declaration::Const(c) = &p.declarations[2] else {
            panic!()
        };
        assert_eq!(
            fields(&c.value),
            [
                "id=StringLiteral(\"a\")",
                "title=StringLiteral(\"x\")",
                "tone=StringLiteral(\"loud\")",
                "note=Null",
                "done=BoolLiteral(false)"
            ]
        );
        let Declaration::Page(page) = &p.declarations[3] else {
            panic!()
        };
        let StatementKind::State(st) = &page.body[0].kind else {
            panic!()
        };
        assert!(fields(&st.value).contains(&"done=BoolLiteral(false)".to_string()));
        let StatementKind::UIElement(el) = &page.body[1].kind else {
            panic!()
        };
        let StatementKind::Log(e) = &el.events[0].body[0].kind else {
            panic!("{:?}", el.events[0].body[0])
        };
        let f = fields(e);
        assert!(
            f.contains(&"done=BoolLiteral(true)".to_string())
                && f.contains(&"tone=StringLiteral(\"calm\")".to_string()),
            "{f:?}"
        );
    }

    #[test]
    fn a_record_built_with_nothing_given_carries_every_field() {
        let p = lowered(
            "type Offers { definition: Bool = false, note: String? }\ntype Card { offers: Offers = Offers() }\nconst O = Offers()\ncomponent Box(offers: Offers = Offers(), card: Card = Card()) { Text(\"x\") }\npage P(path: \"/\") { state c = Card()\n Text(\"{c.offers.definition}{Date()}\") }",
        );
        let fields = |e: &Expr| -> Vec<String> {
            let Expr::Record(_, f) = e else {
                panic!("{e:?}")
            };
            f.iter().map(|(k, v)| format!("{k}={v:?}")).collect()
        };
        let Declaration::Const(c) = &p.declarations[2] else {
            panic!()
        };
        assert_eq!(
            fields(&c.value),
            ["definition=BoolLiteral(false)", "note=Null"]
        );
        let Declaration::Component(b) = &p.declarations[3] else {
            panic!()
        };
        assert_eq!(
            fields(b.props[0].default.as_ref().unwrap()),
            ["definition=BoolLiteral(false)", "note=Null"]
        );
        // A field's default is built the same way, inside the record.
        let card = fields(b.props[1].default.as_ref().unwrap());
        assert!(card[0].starts_with("offers=Record(\"Offers\""), "{card:?}");
        assert!(card[0].contains("definition"), "{card:?}");
        let Declaration::Page(page) = &p.declarations[4] else {
            panic!()
        };
        let StatementKind::State(st) = &page.body[0].kind else {
            panic!()
        };
        assert!(fields(&st.value)[0].contains("definition"));
        // A call of a name no record has is still a call.
        let StatementKind::UIElement(el) = &page.body[1].kind else {
            panic!()
        };
        assert!(format!("{:?}", el.args).contains("FunctionCall(\"Date\", [])"));
    }

    /// A flag the component does not take is answered with the one meant
    /// and the component's own flags, grouped by what they set; the
    /// animation and speed flags every element takes are named once.
    #[test]
    fn an_unknown_flag_lists_the_component_s_own_flags_briefly() {
        let program = crate::syntax::parse_source(
            "page P(path: \"/\") {\n    Button(\"Go\").primry\n    Divider.huge\n}\n",
            "t.wf",
        )
        .unwrap();
        let findings = super::check(&program, &|_| "t.wf".into());
        let hints: Vec<&str> = findings
            .errors
            .iter()
            .filter(|e| e.code == "E103")
            .filter_map(|e| e.hint.as_deref())
            .collect();
        assert_eq!(hints.len(), 2, "{:?}", findings.errors);
        let button = hints[0];
        assert!(
            button.starts_with("Did you mean `.primary`? Its tones are .primary, "),
            "{button}"
        );
        assert!(
            button.contains("; its sizes are .sm, .md, .lg;"),
            "{button}"
        );
        assert!(
            button.ends_with("; and the animation flags every element takes"),
            "{button}"
        );
        for universal in [".fadeIn", ".slideUp", ".fast", ".slow", ".trapFocus"] {
            assert!(!button.contains(universal), "{universal} in {button}");
        }
        // The fix still offers the flag meant.
        let fix = findings.errors.iter().find(|e| e.code == "E103").unwrap();
        assert_eq!(fix.plans.len(), 1);
        assert_eq!(
            hints[1],
            "It takes only the animation flags every element takes"
        );
    }

    /// A built-in's rewrite the compiler could not read back is an error at
    /// the call, naming what was written, so the page is not built without
    /// it.
    #[test]
    fn a_rewrite_that_did_not_parse_is_an_error_at_the_call() {
        let failure = super::expand::Failure {
            component: "Callout".into(),
            span: Span {
                line: 4,
                col: 5,
                ..Span::default()
            },
            source: "Markdown(\"x\"".into(),
            error: "expected `)`".into(),
        };
        let d = super::expansion_error(&failure, "src/pages/Home.wf");
        assert_eq!((d.code, d.line, d.column), ("E901", 4, 5));
        assert!(d.message.contains("`Callout`"), "{}", d.message);
        let hint = d.hint.unwrap_or_default();
        assert!(
            hint.contains("Markdown(\"x\"") && hint.contains("expected `)`"),
            "{hint}"
        );
        // A program whose rewrites all read back has no such error.
        let program = crate::syntax::parse_source(
            "page P(path: \"/\") {\n    Callout(\"Run it.\").tip\n    Stat(\"Users\", value: 3)\n}\n",
            "t.wf",
        )
        .unwrap();
        let findings = super::check(&program, &|_| "t.wf".into());
        assert!(
            !findings.errors.iter().any(|e| e.code == "E901"),
            "{:?}",
            findings.errors
        );
    }

    #[test]
    fn lowering_is_idempotent() {
        let src = "page P(path: \"/\") { Button(\"x\").primary.lg Row(gap: .md) { Table.Cell(\"h\").header } }";
        let parsed = crate::syntax::parse_source(src, "<t>").unwrap();
        let once = lower(parsed.clone());
        let twice = lower(once.clone());
        assert_eq!(format!("{once:?}"), format!("{twice:?}"));
        let f = check(&parsed, &|_| "<t>".to_string());
        assert!(f.errors.is_empty(), "{:?}", f.errors);
    }

    #[test]
    fn an_easing_name_becomes_its_timing_function() {
        let src = "page P(path: \"/\") { state open = true\n if open { Text(\"x\", exit: .fadeOut, easing: \"spring\").fadeIn }\n Card { Text(\"y\", exit: .fadeOut, easing: \"easeOut\") } }";
        let program = lowered(src);
        let Declaration::Page(page) = &program.declarations[0] else {
            panic!()
        };
        let StatementKind::If(i) = &page.body[1].kind else {
            panic!("{:?}", page.body[1].kind)
        };
        let anim = i.animate.as_ref().unwrap();
        assert_eq!(anim.easing.as_deref(), Some("var(--ease-spring)"));
        let StatementKind::UIElement(card) = &page.body[2].kind else {
            panic!()
        };
        let StatementKind::UIElement(text) = &card.children[0].kind else {
            panic!()
        };
        assert!(text.args.iter().any(|a| matches!(a, Arg::Named(k, Expr::StringLiteral(v)) if k == "data-wf-easing" && v == "ease-out")), "{:?}", text.args);
    }

    #[test]
    fn a_components_own_prop_shadows_a_universal_motion_prop() {
        let src = "component DeployRow(duration: String, delay: String) { Text(duration)  Text(delay) }\npage P(path: \"/\") { state open = true\n DeployRow(duration: \"22.4 s\", delay: \"none\", exit: .fadeOut)\n if open { DeployRow(duration: \"1 s\", delay: \"x\").fadeIn } }";
        let program = lowered(src);
        let Declaration::Page(page) = &program.declarations[1] else {
            panic!()
        };
        let StatementKind::UIElement(row) = &page.body[1].kind else {
            panic!()
        };
        let named = |el: &UIElement, k: &str| {
            el.args
                .iter()
                .any(|a| matches!(a, Arg::Named(key, _) if key == k))
        };
        assert!(
            named(row, "duration") && named(row, "delay"),
            "{:?}",
            row.args
        );
        assert!(
            named(row, "data-wf-exit") && !named(row, "data-wf-duration"),
            "{:?}",
            row.args
        );
        let StatementKind::If(i) = &page.body[2].kind else {
            panic!()
        };
        let anim = i.animate.as_ref().unwrap();
        assert_eq!(anim.enter, "fadeIn");
        assert_eq!(anim.duration, None);
        assert_eq!(anim.delay, None);
        let StatementKind::UIElement(inner) = &i.then_body[0].kind else {
            panic!()
        };
        assert!(
            named(inner, "duration") && named(inner, "delay"),
            "{:?}",
            inner.args
        );
    }
}
