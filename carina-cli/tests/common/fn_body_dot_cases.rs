//! Approved #4599 rows. Only function bodies gain keyed-loop dot selection.

use super::{Kind, write};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Diagnostic {
    pub message: String,
    pub file: String,
    /// One-based start, or no range (the existing #4597 provenance errors).
    pub start: Option<(u32, u32)>,
}

pub fn diagnostic(message: &str, file: &str, start: Option<(u32, u32)>) -> Diagnostic {
    Diagnostic {
        message: message.into(),
        file: file.into(),
        start,
    }
}

pub const UNKNOWN: &str = "unknown binding 'children' in reference children.a";
pub const MISSING: &str = "Undefined identifier `children.zzz`. Did you mean `children.a`?";
pub const INDEXED: &str = "cannot apply access .a to list(mock.test.resource)";
pub const LENGTH: &str = "length() argument must be a List, Map, or String, got EnumIdentifier";
pub const DEFAULT_TYPE: &str = "function 'pick': parameter 'value' is declared as String, but its argument has no known type, so validate cannot prove it fits. Pass a value known at validate, or give the argument a type that proves it fits.";

/// Row 5-4's independently measured inputs and complete error records.
#[derive(serde::Deserialize)]
pub struct DeferredCallCase {
    pub files: std::collections::BTreeMap<String, String>,
    pub cli_status: i32,
    pub cli_errors: Vec<serde_json::Value>,
    pub lsp_errors: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
    #[serde(default)]
    pub plan_text: Option<String>,
}

impl DeferredCallCase {
    pub fn write(&self, root: &Path) {
        write(root, "providers.crn", "provider mock {}\n");
        write(
            root,
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        for (name, source) in &self.files {
            write(root, name, source);
        }
    }
}

pub fn deferred_call_case(name: &str) -> DeferredCallCase {
    let mut cases: std::collections::BTreeMap<String, DeferredCallCase> =
        serde_json::from_str(include_str!("fn_body_dot_5_4_cases.json")).unwrap();
    let case = cases.remove(name).expect("row 5-4 shape");
    assert_eq!(case.cli_status == 0, case.cli_errors.is_empty());
    assert_eq!(
        case.files.keys().collect::<Vec<_>>(),
        case.lsp_errors.keys().collect::<Vec<_>>()
    );
    case
}

/// Row 5-5 includes the measured plan body for every passing shape.
pub fn deferred_template_case(name: &str) -> DeferredCallCase {
    let mut cases: std::collections::BTreeMap<String, DeferredCallCase> =
        serde_json::from_str(include_str!("fn_body_dot_5_5_cases.json")).unwrap();
    let case = cases.remove(name).expect("row 5-5 shape");
    assert_eq!(case.cli_status == 0, case.cli_errors.is_empty());
    assert_eq!(case.cli_status == 0, case.plan_text.is_some());
    assert_eq!(
        case.files.keys().collect::<Vec<_>>(),
        case.lsp_errors.keys().collect::<Vec<_>>()
    );
    case
}

#[derive(Debug)]
pub struct Case {
    pub label: String,
    pub files: Vec<(&'static str, String)>,
    pub opened: Vec<&'static str>,
    pub cli: Vec<Diagnostic>,
    pub lsp: Vec<Diagnostic>,
    pub equivalent: Option<(&'static str, &'static str)>,
}

impl Case {
    pub fn write(&self, root: &Path, subscript: bool) {
        write(root, "providers.crn", "provider mock {}\n");
        write(
            root,
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        for (name, source) in &self.files {
            let source = if subscript {
                let (dot, bracket) = self.equivalent.expect("equivalent subscript");
                source.replace(dot, bracket)
            } else {
                source.clone()
            };
            write(root, name, &source);
        }
    }

    fn module(mut self) -> Self {
        for (name, _) in &mut self.files {
            assert_eq!(*name, "main.crn");
            *name = "mod/main.crn";
        }
        self.files.push((
            "main.crn",
            "let m = use { source = './mod' }\nlet mi = m { value = 'q' }\n".into(),
        ));
        self.files
            .push(("mod/arguments.crn", "arguments { value: String }\n".into()));
        self.opened = vec!["mod/main.crn"];
        for finding in self.cli.iter_mut().chain(&mut self.lsp) {
            finding.file = "mod/main.crn".into();
        }
        self
    }
}

pub fn loop_source(kind: Kind) -> &'static str {
    match kind {
        Kind::Map => {
            "let children = for k, v in ({ a = 'x' }) { mock.test.resource { name = v } }\n"
        }
        Kind::ValueKeyed => {
            "let children = for item in ['a'] { mock.test.resource { name = item } }\n"
        }
        Kind::Indexed => {
            "let children = for (i, item) in ['a'] { mock.test.resource { name = item } }\n"
        }
        _ => unreachable!("function-body loop kind"),
    }
}

fn case(row: &str, kind: Kind, tail: &str) -> Case {
    Case {
        label: format!("{row}, {kind:?}"),
        files: vec![("main.crn", format!("{}{tail}", loop_source(kind)))],
        opened: vec!["main.crn"],
        cli: Vec::new(),
        lsp: Vec::new(),
        equivalent: None,
    }
}

const PICK: &str =
    "fn pick(): String { children.a.name }\nlet r = mock.test.resource { name = pick() }\n";
const DEFERRED: &str = "fn selected(x: String): String { \"${x}-${children.a.name}\" }\n";
const OTHER: &str = "let other = mock.test.resource { name = 'other' comment = selected(g()) }\n";
const G: &str = "fn g(): String { 'gee' }\n";
const DEFAULT: &str = "fn pick(x: String = children.a.name): String { x }\n";
const CALL: &str = "let r = mock.test.resource { name = pick() }\n";

pub fn cases(row: &str) -> Vec<Case> {
    use Kind::{Indexed, Map, ValueKeyed};
    if row == "5-1-dotted-key-module" {
        let mut c = cases("5-2").remove(0);
        c.label = row.into();
        for (_, source) in &mut c.files {
            *source = source.replace("{ a = 'x' }", "{ 'a.b' = 'x' }");
        }
        let message = "Undefined identifier `children.zzz`. In-scope names: children, children['a.b'], pick, r, value (let / upstream_state / read / module / function / for / fn / arguments)";
        for finding in c.cli.iter_mut().chain(&mut c.lsp) {
            finding.message = message.into();
        }
        return vec![c];
    }
    if matches!(row, "5-1-deferred-template" | "5-1-sibling-call") {
        return cases("5-1")
            .into_iter()
            .map(|mut c| {
                c.label = format!("{row}: {}", c.label);
                let declarations = c.files.remove(0).1.replace(CALL, "");
                let caller = if row == "5-1-deferred-template" {
                    "let source = mock.test.resource { name = 'source' }\nlet rs = for x in source.domain_validation_options { mock.test.resource { name = pick() } }\n"
                } else {
                    CALL
                };
                c.files = vec![("fns.crn", declarations), ("main.crn", caller.into())];
                c.opened = vec!["fns.crn", "main.crn"];
                for finding in c.cli.iter_mut().chain(&mut c.lsp) {
                    finding.file = "fns.crn".into();
                }
                // Main's deferred subscript differs from 5-1 (recorded in the
                // review evidence). The candidate's two spellings must agree.
                c
            })
            .collect();
    }
    let kinds: &[Kind] = match row {
        "1-1" | "1-2" | "1-4" | "1-6" => &[Map, ValueKeyed],
        "2-1" | "2-2" | "3-1" | "3-2" => &[Map, ValueKeyed, Indexed],
        _ => &[Map],
    };
    if matches!(row, "5-1" | "5-2" | "5-3") {
        return [
            (Map, "children.zzz.name", MISSING),
            (Indexed, "children.a.name", INDEXED),
            (
                Map,
                "children.0.name",
                "cannot apply access .0 to keyed loop group",
            ),
            (
                Map,
                "children.3rd.name",
                "cannot apply access .3rd to keyed loop group",
            ),
        ]
        .into_iter()
        .map(|(kind, expression, message)| {
            let called = row != "5-3";
            let mut c = case(
                row,
                kind,
                &format!(
                    "fn pick(): String {{ {expression} }}\n{}",
                    if called { CALL } else { "" }
                ),
            );
            c.label.push_str(&format!(", {expression}"));
            let finding = diagnostic(message, "main.crn", Some((2, 21)));
            if called {
                c.cli.push(finding.clone());
            }
            c.lsp.push(finding);
            if expression == "children.zzz.name" && row != "5-2" {
                c.equivalent = Some(("children.zzz", "children['zzz']"));
            }
            if row == "5-2" { c.module() } else { c }
        })
        .collect();
    }
    if row == "1-10" {
        return [false, true]
            .into_iter()
            .map(|called| {
                let mut c = case(
                    row,
                    Map,
                    &format!(
                        "fn n(): Int {{ length(children) }}\n{}",
                        if called {
                            "let r = mock.test.resource { name = \"${n()}\" }\n"
                        } else {
                            ""
                        }
                    ),
                );
                c.label
                    .push_str(if called { ", called" } else { ", uncalled" });
                if called {
                    let finding = diagnostic(LENGTH, "main.crn", Some((2, 15)));
                    c.cli.push(finding.clone());
                    c.lsp.push(finding);
                }
                c
            })
            .collect();
    }
    kinds.iter().map(|&kind| {
        let mut c = case(row, kind, PICK);
        match row {
            "1-1" => c.equivalent = Some(("children.a", "children['a']")),
            "1-2" => {
                c.files = vec![("main.crn", PICK.into()), ("loops.crn", loop_source(kind).into())];
                c.opened.push("loops.crn");
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-3" => {
                c.files[0].1 = format!("{PICK}{}", loop_source(kind));
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-4" => {
                c.files[0].1 = format!("{}{DEFERRED}{G}{OTHER}", loop_source(kind));
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-5" => {
                c.files = vec![("main.crn", format!("{}{DEFERRED}", loop_source(kind))), ("other.crn", format!("{OTHER}{G}"))];
                c.opened.push("other.crn");
                // #4597: preserve the current subscript multiset, including duplicates.
                c.cli = vec![diagnostic("missing dependency edge to children.a provenance in ./other.crn", "other.crn", None); 2];
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-6" => {
                c.files[0].1 = format!("{}fn pick(): String {{ children.a.name }}\n", loop_source(kind));
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-7" => {
                c.files[0].1 = format!("{}{}", loop_source(kind).replace("name = v", "name = v tags = { k = 'v' }"), PICK.replace("children.a.name", "children.a.tags['k']"));
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "1-8" => {
                c.files[0].1 = c.files[0].1.replace("{ a = 'x' }", "{ name = 'x' }").replace("children.a.name", "children.name.name");
                c.equivalent = Some(("children.name.name", "children['name'].name"));
            }
            "1-9" => {
                c.files[0].1 = c.files[0].1.replace("children.a.name", "children.a");
                // #4597 also affects bare function-returned child handles.
                let message = "missing dependency edge to children.a provenance in ./main.crn";
                c.cli = vec![diagnostic(message, "main.crn", None); 3];
                c.lsp = vec![diagnostic(message, "main.crn", Some((1, 1)))];
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "2-1" | "2-2" => {
                c.files[0].1 = format!("{}{DEFAULT}{}", loop_source(kind), if row == "2-1" { CALL } else { "" });
                if row == "2-1" { c.cli.push(diagnostic(UNKNOWN, "main.crn", Some((3, 30)))); }
            }
            "3-1" => {
                c.files[0].1 = format!("{}fn pick(children): String {{ children.a.name }}\nlet r = mock.test.resource {{ name = pick({{ a = {{ name = 'param' }} }}) }}\n", loop_source(kind));
            }
            "3-2" => {
                c.files[0].1 = format!("{}fn pick(): String {{\n  let children = {{ a = {{ name = 'local' }} }}\n  children.a.name\n}}\n{CALL}", loop_source(kind));
            }
            "3-3" => {
                c.files[0].1 = format!("{}fn pick(children, value: String = children.a.name): String {{ value }}\nlet r = mock.test.resource {{ name = pick({{ a = {{ name = 'param' }} }}) }}\n", loop_source(kind));
                c.cli = vec![diagnostic(UNKNOWN, "main.crn", Some((3, 30))), diagnostic(DEFAULT_TYPE, "main.crn", Some((3, 37)))];
                c.lsp = vec![diagnostic(DEFAULT_TYPE, "main.crn", Some((3, 37)))];
            }
            "3-4" => {
                c.files[0].1 = format!("{}fn f(): String {{ let children = children.a.name  children }}\nlet r = mock.test.resource {{ name = f() }}\n", loop_source(kind));
                // Main: dot reports "unknown binding 'children' in reference children.a"
                // at main.crn:3:30; subscript passes. The local is not bound in its RHS.
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "3-5" => {
                c.files[0].1 = format!("{}let alias = children\nfn f(): String {{ alias.a.name }}\nlet r = mock.test.resource {{ name = f() }}\n", loop_source(kind));
                // Keep main: only direct loop declarations enter the function body scope.
                c.cli = vec![diagnostic("unknown binding 'alias' in reference alias.a", "main.crn", Some((4, 30)))];
            }
            "4-1" => {
                c = c.module();
                c.opened.insert(0, "main.crn");
                c.equivalent = Some(("children.a", "children['a']"));
            }
            "4-2" => {
                c = c.module();
                c.files.iter_mut().find(|(name, _)| *name == "main.crn").unwrap().1.insert_str(0, loop_source(kind));
                c.files.iter_mut().find(|(name, _)| *name == "mod/main.crn").unwrap().1 = PICK.into();
                c.cli = vec![diagnostic(UNKNOWN, "mod/main.crn", Some((2, 30)))];
                c.lsp = vec![diagnostic("Undefined resource: 'children'. Define it with 'let children = <provider>.<service>.<Type> { ... }'", "mod/main.crn", Some((1, 21)))];
            }
            _ => panic!("unknown #4599 row {row}"),
        }
        c
    }).collect()
}
