//! The confirmed #4302 directory table, shared by the CLI and LSP tests.

use std::path::{Path, PathBuf};

use serde_json::Value;

// Resolve regex_lite only in the CLI target; LSP tests also include this module.
macro_rules! define_normalize_stream {
    () => {
        fn normalize_stream(stream: &str) -> String {
            // The state flush count and elapsed time are timing-dependent on main, so this
            // test does not pin the final serial or duration.
            let stream = regex_lite::Regex::new(r"State saved \(serial: [0-9]+\)")
                .unwrap()
                .replace_all(stream, "State saved (serial: N)");
            regex_lite::Regex::new(r"took [0-9]+\.[0-9]+s")
                .unwrap()
                .replace_all(&stream, "took N.Ns")
                .into_owned()
        }
    };
}

#[allow(unused_imports)]
pub(crate) use define_normalize_stream;

pub fn table() -> Value {
    serde_json::from_str(include_str!(
        "../fixtures/module_boundary_type_promises/expected.json"
    ))
    .unwrap()
}

pub fn case(id: &str) -> Value {
    table()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
        .clone()
}

pub fn round5_case(id: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/module_boundary_type_promises/review-round5.json"
    ))
    .unwrap();
    cases.into_iter().find(|case| case["id"] == id).unwrap()
}

pub fn round6_case(id: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/module_boundary_type_promises/review-round6.json"
    ))
    .unwrap();
    cases.into_iter().find(|case| case["id"] == id).unwrap()
}

pub fn round8_case(id: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/module_boundary_type_promises/review-round8.json"
    ))
    .unwrap();
    cases.into_iter().find(|case| case["id"] == id).unwrap()
}

pub fn round9_case(id: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/module_boundary_type_promises/review-round9.json"
    ))
    .unwrap();
    cases.into_iter().find(|case| case["id"] == id).unwrap()
}

pub fn round6_widened_case(id: &str, annotation: bool) -> Value {
    let (declared, widened) = match id {
        "round6_widened_cidr_union" => ("Ipv4Cidr | Ipv6Cidr", "String"),
        "round6_widened_mixed_union" => ("Ipv4Cidr | 'dev'", "String | 'dev'"),
        "round6_widened_literal_prefix_union" => {
            ("'dev' | 'prod' | Ipv4Cidr", "'dev' | 'prod' | String")
        }
        _ => panic!("unknown round-6 widening case {id}"),
    };
    review_case(declared, Some(widened), r#""${''}${up.s}""#, annotation)
}

pub struct Directory {
    temporary: tempfile::TempDir,
    pub root: PathBuf,
}

impl Directory {
    pub fn new(case: &Value) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("project");
        let directory = Self { temporary, root };
        let table = table();
        directory.write_files(&directory.root, &table["common"]);
        directory.write_files(&directory.root, &case["files"]);
        let upstream = directory.upstream();
        directory.write_files(&upstream, &table["common"]);
        directory.write_files(&upstream, &table["upstream"]);
        std::fs::create_dir_all(directory.home()).unwrap();
        directory
    }

    pub fn upstream(&self) -> PathBuf {
        self.temporary.path().join("upstream")
    }

    pub fn home(&self) -> PathBuf {
        self.temporary.path().join("home")
    }

    pub fn write(&self, relative: &str, source: &str) {
        write(&self.root.join(relative), source);
    }

    fn write_files(&self, root: &Path, files: &Value) {
        for (relative, source) in files.as_object().unwrap() {
            write(&root.join(relative), source.as_str().unwrap());
        }
    }
}

fn write(path: &Path, source: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, source).unwrap();
}

/// All new rows have a single-line value followed by the enclosing block's ` }`.
pub fn expected_diagnostic(case: &Value) -> (String, u32, u32, u32, String) {
    let stderr = case["expected"]["validate_stderr"].as_str().unwrap();
    let (location, message) = stderr
        .strip_prefix("Error: ")
        .unwrap()
        .trim_end_matches('\n')
        .split_once(": ")
        .unwrap();
    let mut location = location.rsplitn(3, ':');
    let column = location.next().unwrap().parse::<u32>().unwrap() - 1;
    let line = location.next().unwrap().parse::<u32>().unwrap() - 1;
    let file = location.next().unwrap().strip_prefix("./").unwrap();
    let source = case["files"][file].as_str().unwrap();
    let value_line = source.lines().nth(line as usize).unwrap();
    let end = value_line
        .strip_suffix(" }")
        .unwrap()
        .encode_utf16()
        .count() as u32;
    (file.into(), line, column, end, message.into())
}

/// Round-4 boundaries use the same authored files and exact diagnostic contract.
pub fn review_case(declared: &str, widened: Option<&str>, value: &str, annotation: bool) -> Value {
    let mut case = case("2-1");
    let (file, line, column, position, repair) = if annotation {
        case["files"]["main.crn"] =
            "let child = use { source = './child' }\nlet m = child { input = '10.0.0.0/16' }\n"
                .into();
        let prefix = format!("attributes {{ out: {declared} = ");
        case["files"]["child/main.crn"] = format!(
            "arguments {{ input: String }}\n{prefix}{} }}\nlet flag = true\n",
            value.replace("up.s", "input")
        )
        .into();
        (
            "child/main.crn",
            2,
            prefix.len() + 1,
            "attribute 'out'",
            "attribute",
        )
    } else {
        case["files"]["main.crn"] = format!("let up = upstream_state {{ source = '../upstream' }}\nlet child = use {{ source = './child' }}\nlet m = child {{ a = {value} }}\nlet flag = true\n").into();
        case["files"]["child/main.crn"] = format!("arguments {{ a: {declared} }}\n").into();
        (
            "main.crn",
            3,
            21,
            "module call 'm': argument 'a'",
            "argument",
        )
    };
    let stderr = match widened {
        Some(widened) => format!(
            "Error: ./{file}:{line}:{column}: {position} is declared as {declared}, but its value has type {widened}, so validate cannot prove it fits. Pass a value known at validate, or declare the {repair} as {widened} and let the resource attribute that receives it check the value.\n"
        ),
        None => String::new(),
    };
    case["expected"]["validate_stderr"] = stderr.into();
    case["expected"]["validate_exit"] = if widened.is_some() { 1 } else { 0 }.into();
    case["expected"]["plan_exit"] = case["expected"]["validate_exit"].clone();
    case["status"] = if widened.is_some() {
        "new_rejection"
    } else {
        "unchanged"
    }
    .into();
    case
}
