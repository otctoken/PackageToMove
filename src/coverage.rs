//! Cheap per-function checks of the printer output. These do not establish
//! control-flow or operand equivalence. Rebuild with Sui for those diagnostics.
use move_binary_format::file_format::{Bytecode as B, CompiledModule};
use std::collections::{BTreeMap, BTreeSet};

/// The printer always qualifies ordinary calls, even within the current module.
/// Keep the module path and the generic flag for each occurrence, including nested calls.
fn visit_calls(source: &str, mut visit: impl FnMut(&str, &str, bool)) {
    let bytes = source.as_bytes();
    let mut cursor = 0;

    while cursor + 1 < bytes.len() {
        if bytes[cursor] != b':' || bytes[cursor + 1] != b':' {
            cursor += 1;
            continue;
        }

        let mut end = cursor + 2;
        let quoted = bytes.get(end) == Some(&b'`');
        if quoted {
            end += 1;
        }
        let name_start = end;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        let name_end = end;
        if quoted && bytes.get(end) == Some(&b'`') {
            end += 1;
        } else if quoted {
            cursor = end;
            continue;
        }
        if name_end == name_start {
            cursor += 2;
            continue;
        }

        let mut next = end;
        let mut generic = false;
        if next < bytes.len() && bytes[next] == b'<' {
            generic = true;
            let mut depth = 0usize;
            while next < bytes.len() {
                match bytes[next] {
                    b'<' => depth += 1,
                    b'>' => {
                        depth -= 1;
                        if depth == 0 {
                            next += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                next += 1;
            }
        }
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if bytes.get(next) == Some(&b'(') {
            let mut start = cursor;
            while start > 0
                && (bytes[start - 1].is_ascii_alphanumeric()
                    || matches!(bytes[start - 1], b'_' | b':' | b'`'))
            {
                start -= 1;
            }
            visit(
                &source[start..cursor],
                &source[name_start..name_end],
                generic,
            );
        }
        cursor = end;
    }
}

pub(super) fn rendered_write_ref_count(source: &str) -> usize {
    let bytes = source.as_bytes();
    let mut count = 0;
    let mut cursor = 0;

    while cursor < bytes.len() {
        if bytes[cursor] != b'*' {
            cursor += 1;
            continue;
        }

        let mut next = cursor + 1;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }

        if next < bytes.len() && bytes[next] == b'(' {
            let mut depth = 0usize;
            while next < bytes.len() {
                match bytes[next] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            next += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                next += 1;
            }
        } else {
            while next < bytes.len()
                && (bytes[next].is_ascii_alphanumeric()
                    || matches!(bytes[next], b'_' | b'.' | b'[' | b']'))
            {
                next += 1;
            }
        }

        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if next < bytes.len() && bytes[next] == b'=' && bytes.get(next + 1).copied() != Some(b'=') {
            count += 1;
        }
        cursor += 1;
    }

    count
}

// Source comes from the Move printer. It emits byte arrays as typed numbers,
// so there are no string literals containing braces, comments or identifiers.
fn function_bodies(source: &str) -> Result<BTreeMap<&str, Option<&str>>, String> {
    let bytes = source.as_bytes();
    let is_identifier_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut bodies = BTreeMap::new();
    let mut cursor = 0;

    while cursor + 3 <= bytes.len() {
        let Some(relative) = source[cursor..].find("fun") else {
            break;
        };
        let start = cursor + relative;
        // `fun` can also be an escaped module, field or function identifier.
        let before_is_identifier =
            start > 0 && (is_identifier_byte(bytes[start - 1]) || bytes[start - 1] == b'`');
        let after_is_identifier = start + 3 < bytes.len() && is_identifier_byte(bytes[start + 3]);
        if before_is_identifier || after_is_identifier {
            cursor = start + 3;
            continue;
        }

        let rest = source[start + 3..].trim_start().trim_start_matches('`');
        let name = &rest[..rest.bytes().take_while(|b| is_identifier_byte(*b)).count()];
        if name.is_empty() || bodies.insert(name, None).is_some() {
            return Err(format!(
                "Missing or duplicate function identifier: {name:?}"
            ));
        }
        let mut signature_end = start + 3;
        while signature_end < bytes.len()
            && bytes[signature_end] != b'{'
            && bytes[signature_end] != b';'
        {
            signature_end += 1;
        }
        if signature_end == bytes.len() {
            return Err(format!("{name}: incomplete signature"));
        }
        if bytes[signature_end] == b';' {
            cursor = signature_end.saturating_add(1);
            continue;
        }

        let body_start = signature_end + 1;
        let mut depth = 1usize;
        let mut body_end = body_start;
        while body_end < bytes.len() && depth > 0 {
            match bytes[body_end] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            body_end += 1;
        }
        if depth != 0 {
            return Err(format!("{name}: incomplete body"));
        }
        bodies.insert(name, Some(&source[body_start..body_end - 1]));
        cursor = body_end;
    }
    Ok(bodies)
}

// The printer only emits single-path imports. Type imports have two "::"
// separators and must not shadow a module alias when resolving a callee.
fn module_aliases(source: &str) -> BTreeMap<String, String> {
    source
        .lines()
        .filter_map(|line| {
            let import = line.trim().strip_prefix("use ")?.strip_suffix(';')?;
            let (path, alias) = import.split_once(" as ").unwrap_or((import, ""));
            let (_, name) = path.split_once("::")?;
            if name.contains("::") {
                return None;
            }
            let alias = if alias.is_empty() { name } else { alias };
            Some((alias.trim_matches('`').to_owned(), path.replace('`', "")))
        })
        .collect()
}

#[derive(Default)]
struct Coverage {
    operations: BTreeMap<&'static str, usize>,
    calls: BTreeMap<(String, bool), usize>,
}

impl Coverage {
    fn add(&mut self, op: &'static str, n: usize) {
        if n != 0 {
            *self.operations.entry(op).or_default() += n;
        }
    }

    fn bytecode(module: &CompiledModule, code: &[B]) -> Self {
        let mut counts = Self::default();
        for op in code {
            let kind = match op {
                B::Call(_) | B::CallGeneric(_) => {
                    let (handle, generic) = match op {
                        B::Call(h) => (*h, false),
                        B::CallGeneric(i) => (module.function_instantiation_at(*i).handle, true),
                        _ => unreachable!(),
                    };
                    let f = module.function_handle_at(handle);
                    let m = module.module_handle_at(f.module);
                    let id = format!(
                        "0x{}::{}::{}",
                        module.address_identifier_at(m.address).short_str_lossless(),
                        module.identifier_at(m.name),
                        module.identifier_at(f.name)
                    );
                    *counts.calls.entry((id, generic)).or_default() += 1;
                    continue;
                }
                B::Abort => "abort",
                B::WriteRef => "WriteRef",
                B::FreezeRef => "FreezeRef",
                B::Add => "+",
                B::Sub => "-",
                B::Mul => "*",
                B::Div => "/",
                B::Mod => "%",
                B::Shl => "<<",
                B::Shr => ">>",
                B::BitOr => "|",
                B::BitAnd => "&",
                B::Xor => "^",
                // The structurer may negate a guard and exchange its arms.
                B::Eq | B::Neq => "equality",
                B::Lt | B::Ge => "lt/ge",
                B::Gt | B::Le => "gt/le",
                B::CastU8 => "as u8",
                B::CastU16 => "as u16",
                B::CastU32 => "as u32",
                B::CastU64 => "as u64",
                B::CastU128 => "as u128",
                B::CastU256 => "as u256",
                B::VecPack(..) => "VecPack",
                B::VecUnpack(_, 0) => "destroy_empty",
                B::VecImmBorrow(_) | B::VecMutBorrow(_) => "VecBorrow",
                B::VecLen(_) => "length",
                B::VecPushBack(_) => "push_back",
                B::VecPopBack(_) => "pop_back",
                B::VecSwap(_) => "swap",
                _ => continue,
            };
            counts.add(kind, 1);
        }
        counts
    }

    fn rendered(body: &str, aliases: &BTreeMap<String, String>, legacy: bool) -> Self {
        let mut counts = Self::default();
        visit_calls(body, |path, name, generic| {
            // Only the named std vector operations are intrinsics. Numeric
            // addresses and user modules named vector are ordinary calls.
            if path == "std::vector" {
                match name {
                    "destroy_empty" => return counts.add("destroy_empty", 1),
                    "length" if legacy => return counts.add("length", 1),
                    "push_back" if legacy => return counts.add("push_back", 1),
                    "pop_back" if legacy => return counts.add("pop_back", 1),
                    "swap" if legacy => return counts.add("swap", 1),
                    "borrow" | "borrow_mut" if legacy => return counts.add("VecBorrow", 1),
                    _ => {}
                }
            }
            let path = path.replace('`', "");
            let path = aliases.get(&path).unwrap_or(&path);
            *counts
                .calls
                .entry((format!("{path}::{name}"), generic))
                .or_default() += 1;
        });
        let occurrences = |s: &str| body.matches(s).count();
        counts.add("abort", occurrences("abort ") + occurrences("assert!("));
        counts.add("WriteRef", rendered_write_ref_count(body));
        counts.add(
            "FreezeRef",
            body.match_indices("freeze(")
                .filter(|(i, _)| {
                    !body[..*i]
                        .ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | ':'))
                })
                .count(),
        );
        for symbol in ["+", "-", "*", "/", "%", "<<", ">>", "|", "&", "^"] {
            counts.add(symbol, occurrences(&format!(" {symbol} ")));
        }
        for cast in ["as u8", "as u16", "as u32", "as u64", "as u128", "as u256"] {
            counts.add(cast, occurrences(&format!(" {cast}")));
        }
        // Lowering labeled transfers to legacy syntax adds comparisons of
        // this reserved synthetic local only. Never subtract user predicates.
        let dispatch = if legacy {
            occurrences("__legacy_loop_transfer == ")
        } else {
            0
        };
        counts.add(
            "equality",
            occurrences(" == ") + occurrences(" != ") - dispatch,
        );
        counts.add("lt/ge", occurrences(" < ") + occurrences(" >= "));
        counts.add("gt/le", occurrences(" > ") + occurrences(" <= "));
        // Every VecPack prints vector<T>[...]. The only other brackets in
        // printed function bodies are Move 2024 vector indexing operations.
        let packs = occurrences(">[");
        counts.add("VecPack", packs);
        if !legacy {
            counts.add("VecBorrow", occurrences("[") - packs);
        }
        for method in ["length", "push_back", "pop_back", "swap"] {
            counts.add(method, occurrences(&format!(".{method}(")));
        }
        counts
    }
}

pub(super) fn check(module: &CompiledModule, source: &str, legacy: bool) -> Vec<String> {
    let source = source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");
    let bodies = match function_bodies(&source) {
        Ok(bodies) => bodies,
        Err(reason) => return vec![reason],
    };
    let name = |index| {
        module
            .identifier_at(module.function_handle_at(index).name)
            .as_str()
    };
    let expected: BTreeSet<_> = module
        .function_defs()
        .iter()
        .map(|f| name(f.function))
        .collect();
    let rendered: BTreeSet<_> = bodies.keys().copied().collect();
    if expected != rendered {
        return vec![format!(
            "function symbols mismatch: missing {:?}; extra {:?}",
            expected.difference(&rendered).collect::<Vec<_>>(),
            rendered.difference(&expected).collect::<Vec<_>>()
        )];
    }
    let aliases = module_aliases(&source);
    let mut warnings = Vec::new();
    for f in module.function_defs() {
        let name = name(f.function);
        let (code, body) = match (&f.code, bodies[name]) {
            (None, None) => continue,
            (Some(code), Some(body)) => (&code.code, body),
            _ => {
                warnings.push(format!("{name}: native declaration/body mismatch"));
                continue;
            }
        };
        let expected = Coverage::bytecode(module, code);
        let actual = Coverage::rendered(body, &aliases, legacy);
        if expected.calls != actual.calls {
            let changed = expected
                .calls
                .keys()
                .chain(actual.calls.keys())
                .find(|key| expected.calls.get(*key) != actual.calls.get(*key))
                .unwrap();
            warnings.push(format!(
                "{name}: call coverage mismatch for {} (generic={}): bytecode {}, source {}",
                changed.0,
                changed.1,
                expected.calls.get(changed).unwrap_or(&0),
                actual.calls.get(changed).unwrap_or(&0)
            ));
        }
        if expected.operations != actual.operations {
            warnings.push(format!(
                "{name}: operation coverage mismatch: bytecode {:?}, source {:?}",
                expected.operations, actual.operations
            ));
        }
    }
    warnings
}

#[cfg(test)]
pub(super) fn rendered_call_counts(source: &str) -> (usize, usize) {
    let coverage = Coverage::rendered(source, &BTreeMap::new(), false);
    (
        coverage.calls.values().sum(),
        coverage
            .calls
            .iter()
            .filter(|((_, generic), _)| *generic)
            .map(|(_, n)| n)
            .sum(),
    )
}

#[cfg(test)]
pub(super) fn rendered_function_sections(source: &str) -> (usize, String) {
    let bodies = function_bodies(source).unwrap();
    (
        bodies.len(),
        bodies
            .values()
            .flatten()
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
    )
}
