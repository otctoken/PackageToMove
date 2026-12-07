// Copyright (c) 2026 SuiScope contributors
// SPDX-License-Identifier: MIT

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use move_binary_format::file_format::{Bytecode, CompiledModule};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use tempfile::TempDir;

pub mod body_compare;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BytecodeVerification {
    pub canonical_input: &'static str,
    pub audit_policy: &'static str,
    pub bytecode_sha256: String,
    pub bytecode_size: usize,
    pub bytecode_verified: bool,
    pub source_view_generated: bool,
    pub function_count: usize,
    pub instruction_count: usize,
    pub constant_count: usize,
    pub abort_count: usize,
    pub branch_count: usize,
    pub backward_branch_count: usize,
    pub generic_call_count: usize,
    pub write_ref_count: usize,
    pub known_instruction_coverage: bool,
    pub control_flow_fully_structured: bool,
    pub audit_warnings: Vec<String>,
    pub friend_functions: Vec<String>,
    pub called_functions: Vec<String>,
}

#[derive(Deserialize)]
struct GraphQlEnvelope {
    data: Option<GraphQlData>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Deserialize)]
struct GraphQlData {
    object: Option<GraphQlObject>,
}

#[derive(Deserialize)]
struct GraphQlObject {
    package: Option<GraphQlPackage>,
}

#[derive(Deserialize)]
struct GraphQlPackage {
    address: String,
    module: Option<GraphQlModule>,
    #[serde(default)]
    linkage: Value,
}

#[derive(Deserialize)]
struct GraphQlModule {
    name: String,
    bytes: Option<String>,
}

#[derive(Deserialize)]
struct GraphQlError {
    message: String,
}

pub fn decode_graphql_module_response(
    response: Value,
    expected_package: &str,
    expected_module: &str,
) -> Result<(Vec<u8>, Value), String> {
    let response: GraphQlEnvelope = serde_json::from_value(response)
        .map_err(|error| format!("Invalid Sui GraphQL response: {error}"))?;
    if let Some(error) = response.errors.and_then(|errors| errors.into_iter().next()) {
        return Err(format!("Sui GraphQL error: {}", error.message));
    }
    let package = response
        .data
        .and_then(|data| data.object)
        .and_then(|object| object.package)
        .ok_or_else(|| "Address is not a Move package or does not exist".to_owned())?;
    if package.address != expected_package {
        return Err("Package address mismatch: refusing substituted upgrade bytecode".to_owned());
    }
    let module = package
        .module
        .ok_or_else(|| format!("Package does not contain module {expected_module}"))?;
    if module.name != expected_module {
        return Err("Sui GraphQL returned an unexpected module".to_owned());
    }
    let encoded = module
        .bytes
        .ok_or_else(|| "Sui GraphQL did not return module bytecode".to_owned())?;
    let bytecode = BASE64
        .decode(encoded)
        .map_err(|error| format!("Invalid module bytecode: {error}"))?;
    Ok((bytecode, package.linkage))
}

fn rendered_call_counts(source: &str) -> (usize, usize) {
    let bytes = source.as_bytes();
    let mut call_count = 0;
    let mut generic_call_count = 0;
    let mut cursor = 0;

    while cursor + 1 < bytes.len() {
        if bytes[cursor] != b':' || bytes[cursor + 1] != b':' {
            cursor += 1;
            continue;
        }

        let mut end = cursor + 2;
        let quoted = bytes.get(end) == Some(&b'`');
        if quoted { end += 1; }
        let name_start = end;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        let name_end = end;
        if quoted && bytes.get(end) == Some(&b'`') { end += 1; }
        else if quoted { cursor = end; continue; }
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
        // VecUnpack(_, 0) is rendered by the decompiler as the source-level
        // intrinsic `std::vector::destroy_empty(...)`. It is a vector bytecode
        // instruction, not a Call/CallGeneric instruction, so it must not
        // inflate ordinary call coverage.
        let is_empty_vec_unpack = bytes[..cursor].ends_with(b"std::vector")
            && &bytes[name_start..name_end] == b"destroy_empty";
        if next < bytes.len() && bytes[next] == b'(' && !is_empty_vec_unpack {
            call_count += 1;
            generic_call_count += usize::from(generic);
        }
        cursor = end;
    }

    (call_count, generic_call_count)
}

fn rendered_write_ref_count(source: &str) -> usize {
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

fn rendered_function_sections(source: &str) -> (usize, String) {
    let source = source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");
    let bytes = source.as_bytes();
    let is_identifier_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut function_count = 0;
    let mut bodies = String::new();
    let mut cursor = 0;

    while cursor + 3 <= bytes.len() {
        let Some(relative) = source[cursor..].find("fun") else {
            break;
        };
        let start = cursor + relative;
        // `fun` can also be an escaped module, field or function identifier.
        let before_is_identifier = start > 0 && (is_identifier_byte(bytes[start - 1]) || bytes[start - 1] == b'`');
        let after_is_identifier = start + 3 < bytes.len() && is_identifier_byte(bytes[start + 3]);
        if before_is_identifier || after_is_identifier {
            cursor = start + 3;
            continue;
        }

        function_count += 1;
        let mut signature_end = start + 3;
        while signature_end < bytes.len()
            && bytes[signature_end] != b'{'
            && bytes[signature_end] != b';'
        {
            signature_end += 1;
        }
        if signature_end == bytes.len() || bytes[signature_end] == b';' {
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
            break;
        }
        bodies.push_str(&source[body_start..body_end - 1]);
        bodies.push('\n');
        cursor = body_end;
    }

    (function_count, bodies)
}

fn inspect_bytecode(
    module: &CompiledModule,
    bytecode: &[u8],
    source: &str,
) -> BytecodeVerification {
    let mut instruction_count = 0;
    let mut abort_count = 0;
    let mut branch_count = 0;
    let mut backward_branch_count = 0;
    let mut call_count = 0;
    let mut generic_call_count = 0;
    let mut write_ref_count = 0;
    let mut freeze_ref_count = 0;
    let mut arithmetic_count = 0;
    let mut comparison_count = 0;
    let mut cast_count = 0;
    let mut empty_vec_unpack_count = 0;
    let mut unsupported_instruction_count = 0;

    for definition in module.function_defs() {
        let Some(code) = &definition.code else {
            continue;
        };
        instruction_count += code.code.len();
        for (offset, instruction) in code.code.iter().enumerate() {
            match instruction {
                Bytecode::Abort => abort_count += 1,
                Bytecode::Branch(target) | Bytecode::BrTrue(target) | Bytecode::BrFalse(target) => {
                    branch_count += 1;
                    if usize::from(*target) <= offset {
                        backward_branch_count += 1;
                    }
                }
                Bytecode::Call(_) => call_count += 1,
                Bytecode::CallGeneric(_) => {
                    call_count += 1;
                    generic_call_count += 1;
                }
                Bytecode::WriteRef => write_ref_count += 1,
                Bytecode::FreezeRef => freeze_ref_count += 1,
                Bytecode::Add
                | Bytecode::Sub
                | Bytecode::Mul
                | Bytecode::Div
                | Bytecode::Mod
                | Bytecode::Shl
                | Bytecode::Shr
                | Bytecode::BitOr
                | Bytecode::BitAnd
                | Bytecode::Xor => arithmetic_count += 1,
                Bytecode::Eq
                | Bytecode::Neq
                | Bytecode::Lt
                | Bytecode::Gt
                | Bytecode::Le
                | Bytecode::Ge => comparison_count += 1,
                Bytecode::CastU8
                | Bytecode::CastU16
                | Bytecode::CastU32
                | Bytecode::CastU64
                | Bytecode::CastU128
                | Bytecode::CastU256 => cast_count += 1,
                Bytecode::VecUnpack(_, count) if *count == 0 => {
                    empty_vec_unpack_count += 1;
                }
                Bytecode::VecUnpack(_, _) => unsupported_instruction_count += 1,
                Bytecode::MutBorrowGlobalDeprecated(_)
                | Bytecode::ImmBorrowGlobalDeprecated(_)
                | Bytecode::ExistsDeprecated(_)
                | Bytecode::MoveFromDeprecated(_)
                | Bytecode::MoveToDeprecated(_) => unsupported_instruction_count += 1,
                _ => {}
            }
        }
    }

    let (rendered_function_count, rendered_bodies) = rendered_function_sections(source);
    let (rendered_call_count, rendered_generic_call_count) = rendered_call_counts(&rendered_bodies);
    let rendered_abort_count =
        rendered_bodies.matches("abort ").count() + rendered_bodies.matches("assert!(").count();
    let rendered_write_ref_count = rendered_write_ref_count(&rendered_bodies);
    let rendered_freeze_ref_count = rendered_bodies.matches("freeze(").count();
    let rendered_arithmetic_count = [
        " + ", " - ", " * ", " / ", " % ", " << ", " >> ", " | ", " & ", " ^ ",
    ]
    .iter()
    .map(|operator| rendered_bodies.matches(operator).count())
    .sum::<usize>();
    let rendered_comparison_count = [" == ", " != ", " < ", " > ", " <= ", " >= "]
        .iter()
        .map(|operator| rendered_bodies.matches(operator).count())
        .sum::<usize>();
    let rendered_cast_count = [
        " as u8", " as u16", " as u32", " as u64", " as u128", " as u256",
    ]
    .iter()
    .map(|cast| rendered_bodies.matches(cast).count())
    .sum::<usize>();
    let rendered_empty_vec_unpack_count = rendered_bodies
        .matches("std::vector::destroy_empty")
        .count();

    let mut audit_warnings = Vec::new();
    // Names are preserved in Move bytecode. Equal function totals alone would
    // not catch an omitted function replaced by an unrelated one.
    let expected_names: std::collections::BTreeSet<String> = module
        .function_defs()
        .iter()
        .map(|f| {
            module
                .identifier_at(module.function_handle_at(f.function).name)
                .to_string()
        })
        .collect();
    let rendered_names: std::collections::BTreeSet<String> = source.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter_map(|line| line.split_once("fun "))
        .map(|(_, rest)| {
            rest.trim_start()
                .trim_start_matches('`')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect();
    if expected_names != rendered_names {
        audit_warnings.push(format!("function symbols mismatch: missing {:?}; extra {:?}",
            expected_names.difference(&rendered_names).collect::<Vec<_>>(),
            rendered_names.difference(&expected_names).collect::<Vec<_>>()));
    }
    let coverage_checks = [
        (
            "function",
            module.function_defs().len(),
            rendered_function_count,
        ),
        ("call", call_count, rendered_call_count),
        (
            "generic call",
            generic_call_count,
            rendered_generic_call_count,
        ),
        ("abort", abort_count, rendered_abort_count),
        ("WriteRef", write_ref_count, rendered_write_ref_count),
        ("FreezeRef", freeze_ref_count, rendered_freeze_ref_count),
        ("arithmetic", arithmetic_count, rendered_arithmetic_count),
        ("comparison", comparison_count, rendered_comparison_count),
        ("cast", cast_count, rendered_cast_count),
        (
            "VecUnpack(0)",
            empty_vec_unpack_count,
            rendered_empty_vec_unpack_count,
        ),
    ];
    for (kind, bytecode_count, source_count) in coverage_checks {
        if bytecode_count != source_count {
            audit_warnings.push(format!(
                "{kind} coverage mismatch: bytecode has {bytecode_count}, source view has {source_count}"
            ));
        }
    }
    if unsupported_instruction_count > 0 {
        audit_warnings.push(format!(
            "{unsupported_instruction_count} deprecated global-storage bytecode instructions are unsupported"
        ));
    }
    let control_flow_fully_structured =
        !source.contains("Did not structure and emit blocks") && !source.contains("goto 'label_");
    if !control_flow_fully_structured {
        audit_warnings.push(
            "Control flow contains unstructured or omitted blocks; use Bytecode IR for audit"
                .to_owned(),
        );
    }
    let known_instruction_coverage =
        unsupported_instruction_count == 0 && audit_warnings.is_empty();

    let function_id = |index| {
        let f = module.function_handle_at(index);
        let m = module.module_handle_at(f.module);
        format!("0x{}::{}::{}", module.address_identifier_at(m.address),
            module.identifier_at(m.name), module.identifier_at(f.name))
    };
    let friend_functions = module.function_defs().iter()
        .filter(|f| f.visibility == move_binary_format::file_format::Visibility::Friend)
        .map(|f| function_id(f.function)).collect();
    let called_functions: std::collections::BTreeSet<_> = module.function_defs().iter()
        .filter_map(|f| f.code.as_ref()).flat_map(|c| c.code.iter()).filter_map(|op| match op {
            Bytecode::Call(index) => Some(function_id(*index)),
            Bytecode::CallGeneric(index) => Some(function_id(module.function_instantiation_at(*index).handle)),
            _ => None,
        }).collect();
    BytecodeVerification {
        canonical_input: "sui-chain-bytecode",
        audit_policy: "fail-closed-v1",
        bytecode_sha256: format!("{:x}", Sha256::digest(bytecode)),
        bytecode_size: bytecode.len(),
        bytecode_verified: true,
        source_view_generated: true,
        function_count: module.function_defs().len(),
        instruction_count,
        constant_count: module.constant_pool().len(),
        abort_count,
        branch_count,
        backward_branch_count,
        generic_call_count,
        write_ref_count,
        known_instruction_coverage,
        control_flow_fully_structured,
        audit_warnings,
        friend_functions,
        called_functions: called_functions.into_iter().collect(),
    }
}

fn enforce_audit_policy(
    source: String,
    verification: BytecodeVerification,
) -> Result<(String, BytecodeVerification), String> {
    if !verification.known_instruction_coverage
        || !verification.control_flow_fully_structured
        || !verification.audit_warnings.is_empty()
    {
        return Err(format!(
            "AUDIT_UNSAFE: decompilation rejected by {} policy: {}",
            verification.audit_policy,
            verification.audit_warnings.join("; ")
        ));
    }
    Ok((source, verification))
}

/// Turns verified Move bytecode into a readable source view.
///
/// The bytecode remains canonical. The generated text is not claimed to be the
/// publisher's original source and is never fed through an AI rewriting step.
pub fn decompile_verified_bytecode(
    bytecode: &[u8],
) -> Result<(String, BytecodeVerification), String> {
    decompile_verified_bytecode_views(bytecode).map(|(source, verification, _)| (source, verification))
}

pub fn decompile_verified_bytecode_views(
    bytecode: &[u8],
) -> Result<(String, BytecodeVerification, Option<String>), String> {
    // Large verified functions exceed the default Windows/Tokio worker stack.
    // Keep stack policy identical for CLI, tests and the production API.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("move-decompiler".into())
            .stack_size(32 * 1024 * 1024)
            .spawn_scoped(scope, || decompile_on_worker(bytecode))
            .map_err(|error| format!("Could not start decompiler worker: {error}"))?
            .join()
            .map_err(|_| "Move decompiler failed while reconstructing control flow".to_owned())?
    })
}

fn decompile_on_worker(bytecode: &[u8]) -> Result<(String, BytecodeVerification, Option<String>), String> {
    let module = CompiledModule::deserialize_with_defaults(bytecode)
        .map_err(|error| format!("Move bytecode parse failed: {error}"))?;
    move_bytecode_verifier::verify_module_unmetered(&module)
        .map_err(|error| format!("Move bytecode verification failed: {error}"))?;

    let workspace =
        TempDir::new().map_err(|error| format!("Could not create temporary directory: {error}"))?;
    let input = workspace.path().join("module.mv");
    let output = workspace.path().join("output");
    fs::write(&input, bytecode)
        .map_err(|error| format!("Could not stage Move bytecode: {error}"))?;
    let paths = move_decompiler::generate_from_files(&[input], &output)
        .map_err(|error| format!("Rust Move decompiler failed: {error}"))?;
    let source_path = paths
        .first()
        .ok_or_else(|| "Rust Move decompiler produced no source view".to_owned())?;
    let source = fs::read_to_string(source_path)
        .map_err(|error| format!("Could not read generated Move source view: {error}"))?;
    let verification = inspect_bytecode(&module, bytecode, &source);
    let (source, verification) = enforce_audit_policy(source, verification)?;
    let legacy_path = source_path.with_extension("legacy.move");
    let legacy_source = if legacy_path.exists() {
        Some(fs::read_to_string(legacy_path).map_err(|error| format!("Could not read legacy view: {error}"))?)
    } else { None };
    Ok((source, verification, legacy_source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RANGE_MODULE: &[u8] =
        include_bytes!("../vendor/move-decompiler-zig/src/test_data/range.mv");
    const TREASURY_MODULE: &str = "oRzrCwYAAAAKAQAOAg4oAzZNBIMBDgWRAZMBB6QClAIIuARgBpgFXgr2BQUM+wVeABsBCAETAgoCGgIcAh0ABAIAAQMHAAICBwEAAAMADAEAAQMBDAEAAQMFDAEAAQUGAgAGBwcAABAAAQAADgIDAAAPBAEAAAwFAQAAFAEGAAEZCAkAAhgLDAEAAwkUFQEAAwsODwECAxEREgEABBULAQEMBBYLAQEMBBcTAQEMBhIJCgAGCggNCxAKBwkNDAMHDQIIAAcIBgADBwsFAQgAAwcIBgELAwEIAAQHCwUBCAADBQcIBgIHCwUBCAALAwEIAAECAQsEAQgAAQoCAQgBAQgHAQkAAQsCAQkAAQgABwkAAgoCCgIKAgsCAQgHBwgGAgsFAQkACwQBCQABCwUBCAADBwsFAQkAAwcIBgELAwEJAAIJAAUCBwsFAQkACwMBCQABAwRDb2luDENvaW5NZXRhZGF0YQZPcHRpb24GU3RyaW5nCFRSRUFTVVJZC1RyZWFzdXJ5Q2FwCVR4Q29udGV4dANVcmwFYXNjaWkEYnVybgRjb2luD2NyZWF0ZV9jdXJyZW5jeQdkZXN0cm95C2R1bW15X2ZpZWxkBWdyYW50CGdyYW50X3RvBGluaXQEbWludApuZXdfdW5zYWZlBm9wdGlvbgtwcm90b2NvbF9pZBRwdWJsaWNfZnJlZXplX29iamVjdBNwdWJsaWNfc2hhcmVfb2JqZWN0D3B1YmxpY190cmFuc2ZlcgRzb21lBnN0cmluZwh0cmFuc2Zlcgh0cmVhc3VyeQp0eF9jb250ZXh0A3VybNdNqyRrDb01CZJI/dH6u8RMFdbuks2pvcJDNiO1GbNuAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAgMIZAAAAAAAAAAKAgUEV1dBTAoCDAtXcmFwcGVkIFdBTAoCAQAKAjY1aHR0cHM6Ly9pbWd1cmx6eC5jb20vdG9rZW4taW1hZ2UvdG9rZW4tdFJVR2stcE5BXy5zdmcAAgENAQAAAAAHEAsAMQkHAQcCBwMHBBEFEQ04AAsBOAEMAjgCCwI4AwIBAQAAAQULAAsBCwI4BAICAQQAAQcLAAsBCwM4BAsCOAUCAwEEAAEFCwALATgGAQIEAQAAAQIxAQIA";
    const BLS_AGGREGATE_MODULE: &str = "oRzrCwcAAAUOAQASAhIwA0KmAQToARwFhAL2Agf6BNQFCM4KYAauCygK1gsfDPULtgkNqxUOD7kVBBG9FQcTxBUEAA4BKQExATUCDAIaAigCNAAgAAEHAAAJAAAAAAcAAQcHAQAABAQAAAQKAAAFAwcBAAEGBQcABwsHAgEAAAAIAgIAACMAAQAAJAIDAAAmBAUAABUGBwAAIgYIAAAhBgkAABgKBAAAEAsMAAAZCwgAABYLDQAALwYOAAA4DxAAAB0RDAAANw8QAAAbEQwAADYSCAABERwWAQABEhwdAQABHhoMAQABJxYcAQABLB0cAQACEyUJAAMrFRYBAAQNKwwABBcnGQAEMhcUAAQzGBkABQ8pKgEABxQWIQIBAAccIhYCAQAIJSMQABYDEgkRCRQIEAkTCBIIEQgQCBQJEwkcIB0gGygCDgoIAAEIAgMLBgEIBQ0IBwEIAAEGCAABCAcBBggCAQ4BDQEDAgYIAgMCBggCBggHAQEBCwMBAwELCAIIBw0EBggCCgIKAgoCAQgJAgYIAg0FBggCBgoCBgoCBgoCCAEUAwMLBgEIBQcKCwYBCAUKCwYBCAULBgEIBQgAAwMDCAANCgsGAQgFAwMLBgEIBAYKCAAKCAAKCAANAQsGAQgFAQcKCQAAAQYKCwYBCAUBBgsGAQgFAQsGAQgEAQYLAwEJAAULAwENDQMLAwEDCwMBDQELAwEJAAEJAAYDCwMBAwMDAwYKCAAHAwMDBggACwgCCAcNAwYKCAACCAcNAQsIAgkACQEDBwsIAgkACQEJAAkBAwoCDg0YAwILBgEIBQsGAQgEBgsGAQgEBggBCAELBgEIBA0CAgMDAgMBAwgAAw0KCwYBCAUDBgoCAwIDAwECAgYLBgEIBAYLBgEIBAEIBAEGCwYBCQABBgoCAwYKAgYKAgYKAgxCbHNDb21taXR0ZWUSQmxzQ29tbWl0dGVlTWVtYmVyEENlcnRpZmllZE1lc3NhZ2UHRWxlbWVudAJHMQJJRA5PbmVDb3JyZWN0Tm9kZQZPcHRpb24GUXVvcnVtDlJlcXVpcmVkV2VpZ2h0DlVuY29tcHJlc3NlZEcxBlZlY01hcAhibHMxMjM4MRZibHMxMjM4MV9taW5fcGtfdmVyaWZ5DWJsc19hZ2dyZWdhdGUFYnl0ZXMIY29udGFpbnMMZGVzdHJveV9ub25lDGRlc3Ryb3lfc29tZRNkaXZpZGVfYW5kX3JvdW5kX3VwBWVtcHR5BWVwb2NoCmZpbmRfaW5kZXgGZzFfc3ViB2dldF9pZHgRZ2V0X21lbWJlcl93ZWlnaHQJZ3JvdXBfb3BzGWluY2x1ZGVzX29uZV9jb3JyZWN0X25vZGUGaW5zZXJ0CWlzX3F1b3J1bQdpc19zb21lB21lbWJlcnMIbWVzc2FnZXMJbl9tZW1iZXJzCG5fc2hhcmRzEW5ld19ibHNfY29tbWl0dGVlGG5ld19ibHNfY29tbWl0dGVlX21lbWJlchVuZXdfY2VydGlmaWVkX21lc3NhZ2UHbm9kZV9pZARub25lBm9iamVjdAZvcHRpb24KcHVibGljX2tleQdyZXZlcnNlBHNvbWUNc3Rha2luZ19pbm5lchJzeXN0ZW1fc3RhdGVfaW5uZXIKdG9fdmVjX21hcBR0b3RhbF9hZ2dyZWdhdGVkX2tleQN1NjQTdW5jb21wcmVzc2VkX2cxX3N1bRV1bmNvbXByZXNzZWRfZzFfdG9fZzEHdmVjX21hcAZ2ZWN0b3IddmVyaWZ5X2NlcnRpZmljYXRlX2FuZF93ZWlnaHQgdmVyaWZ5X29uZV9jb3JyZWN0X25vZGVfaW5fZXBvY2gWdmVyaWZ5X3F1b3J1bV9pbl9lcG9jaAZ3ZWlnaHT9yI99fPMK+rL4LoOA0R7o9w77kOhj0d6GFvrhuwnqdwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIDCAAAAAAAAAAAAwgBAAAAAAAAAAMIAgAAAAAAAAADCAMAAAAAAAAAAAIDKgsGAQgFOQ0mCAcCAgQfCggAIg0VDjALBgEIBAADAAATY0gAAAwNDgEMEgoSQQMMAwYAAAAAAAAAAAwKCwMMEAoKChAjBCkKCgwLChILC0IDEAAUDBUKFUgAACQEHAUgCxIBBwMnCw0LFRYMDQsKBgEAAAAAAAAAFgwKBQsLEgEKAQwTQBQAAAAAAAAAAAwOCxMMFA0UOAAOFEEDDAIGAAAAAAAAAAAMCQsCDA8KCQoPIwRTCgkBDRRFAwwIDQ4MBQsIDAwODBABFAwECwULBEQUCwkGAQAAAAAAAAAWDAkFOgsURgMAAAAAAAAAAAsODAYOBhEZDAcOBxEaDBELAQsNCwALERIBAgABAwAAFgULAAsBCwISAAIAAgMAABYECwAQAhQCAAMDAAAWBAsAEAMUAgAEAwAAFgQLABAEFAIABQMAABYECwAQBUEDAgAGAwAAFgULABAFCwFCAwIABwMAAA0HCwALAREJDAIOAjgBAgAIAwAAGygKAAsBEQkMBQ4FOAEEEwsFOAIMBAsAEAULBEIDEAAUOAMMAgUZCwABCwU4BDgFDAILAgwGDgY4BgQiCwY4BwwDBSYLBjgISAAADAMLAwIACQMAAB4sCwAQBQwHCgdBAwwCBgAAAAAAAAAADAQLAgwGCgQKBiMEJAoEDAUKBwoFQgMQAgoBIQQfCwcBCwEBCwU4CQwDBSoLBAYBAAAAAAAAABYMBAUKCwcBCwEBOAoMAwsDAgAKAwAAHyc4CwwFCwAQBQwHCgdBAwwBBgAAAAAAAAAADAILAQwGCgIKBiMEIwoCDAMKBwsDQgMMBA0FCgQQAhQLBBAAFDgMCwIGAQAAAAAAAAAWDAIFDAsHAQsFAgALAwAACA4KAA4BDgIOA04AEQ8MBAsDCwAQAxQLBBEeAgAMAwAAFg4GAwAAAAAAAAALATQYBgIAAAAAAAAACwAQBBQ0GAYBAAAAAAAAABYmAgANAwAACA4KAA4BDgIOA04BEQ8MBAsDCwAQAxQLBBEeAgAOAwAAFgwGAwAAAAAAAAALATQYCwAQBBQ0BgEAAAAAAAAAFiYCAA8AAAAkzQFIAAAMGEAUAAAAAAAAAAAMGQYAAAAAAAAAAAwaCgARBQwXChcGCAAAAAAAAAARFQwVCgJBJgoVJQQTBR0LAgELAQELAAELAwEHACcLFQwFBgAAAAAAAAAADBALBQwcChAKHCMEggEKEAwRChEKAkEmIwQ0CgILEUImFAwGBTYxAAwGCwYMDjEADA8FOwoPMQgjBHkKDwwSChoKEjQWDBMKDgsSMDEBHDEBIQwUChMKFyYEYAsUIARWBXQLAgELAQELAAELAwEHACcLFCAEdAoAEAULE0IDFAwWCxgOFhAAFBYMGA0ZDhYQARREFAsPMQEWDA8FOwsaBggAAAAAAAAAFgwaCxAGAQAAAAAAAAAWDBAFIwsCAQoAEAQUCxgXDA0LBAwLDgsMCgoKVgALClEACwtQAAoACg0RDASZAQWyAQsBAQsAAQsDAQcCJwsKUQELC1ABCgAKDREOBKoBBbIBCwEBCwABCwMBBwInCwAQBgwJDhkRGQwHDgcRGgwICwkOCBEYDAwODDgNDBsLAQsbCwMRFwTIAQXKAQcBJwsNSwIBAAIBkAGhAQABAAAAAgECAQEBAAEDAC0ALgECAggABgAAAAABAA==";

    #[test]
    fn rendered_call_counter_handles_nested_generic_arguments() {
        let source = r#"
            module 0x1::m;
            use 0x2::dynamic_object_field;
            fun f<T0>() {
                dynamic_object_field::exists_with_type<TypeName, Parameters<vector<T0>>>(
                    &l0.id,
                    l1
                );
                m::plain_call()
            }
        "#;

        assert_eq!(rendered_call_counts(source), (2, 1));
    }

    #[test]
    fn rendered_call_counter_excludes_empty_vec_unpack_intrinsic() {
        let source = r#"
            fun f<T>() {
                bag::destroy_empty(l0);
                std::vector::destroy_empty(l1);
                m::generic<T>()
            }
        "#;

        assert_eq!(rendered_call_counts(source), (2, 1));
    }

    #[test]
    fn enum_acl_early_returns_do_not_leak_variant_guards() {
        // restriction from mainnet package 0xd556a257…ce3cb5, version 11.
        let encoded = include_str!("../tests/fixtures/cetus-restriction.mv.base64");
        let bytes = BASE64.decode(encoded.trim()).unwrap();
        let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
        assert!(verification.audit_warnings.is_empty());
        let (_, tail) = source.split_once("fun is_blocked(").unwrap();
        let (body, _) = tail.split_once("\n}").unwrap();
        assert!(!body.contains("__match"), "{body}");
        assert!(body.contains("BlockEntity::USER") && body.contains("BlockEntity::POSITION"));
        assert_eq!(body.matches("acl::has_role(").count(), 4);
        assert_eq!(body.matches("return true").count(), 2);
    }

    #[test]
    fn switch_arm_calls_are_not_reemitted_at_the_join() {
        let bytecode = BASE64.decode(BLS_AGGREGATE_MODULE).unwrap();
        let (source, verification) = decompile_verified_bytecode(&bytecode).unwrap();

        assert!(verification.audit_warnings.is_empty());
        assert_eq!(source.matches("bls_aggregate::is_quorum(").count(), 1);
        assert_eq!(
            source
                .matches("bls_aggregate::includes_one_correct_node(")
                .count(),
            1
        );
    }

    #[test]
    fn sibling_loop_exit_preserves_result_assignment_and_shared_unwind() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/modular-bounds-package.json"
        )).unwrap();
        let nodes = fixture["data"]["object"]["package"]["modules"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 10);
        for node in nodes {
            let bytes = BASE64.decode(node["bytes"].as_str().unwrap()).unwrap();
            decompile_verified_bytecode(&bytes).unwrap_or_else(|e| panic!("{}: {e}", node["name"]));
        }
        let node = nodes.iter().find(|n| n["name"] == "modular_bounds").unwrap();
        let bytes = BASE64.decode(node["bytes"].as_str().unwrap()).unwrap();
        let module = CompiledModule::deserialize_with_defaults(&bytes).unwrap();
        let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
        assert_eq!(verification.bytecode_sha256,
            "ecb0c7b0e3196299c8f5826aa902de847ce99eae98318b93056e77032af7ca21");
        assert_eq!(verification.function_count, 14);
        assert_eq!(verification.instruction_count, 1157);
        assert!(verification.audit_warnings.is_empty());
        let (_, bodies) = rendered_function_sections(&source);
        assert_eq!(rendered_call_counts(&bodies), (74, 33));
        assert_eq!([" == ", " != ", " < ", " > ", " <= ", " >= "].iter()
            .map(|op| bodies.matches(op).count()).sum::<usize>(), 51);
        assert_eq!([" as u8", " as u16", " as u32", " as u64", " as u128", " as u256"].iter()
            .map(|op| bodies.matches(op).count()).sum::<usize>(), 58);
        let body = source.split("fun try_last_floor_euclidean(").nth(1).unwrap();
        assert!(!body.contains("__dispatch_"));
        assert_eq!(body.matches("vector::is_empty<FloorSearchFrame>").count(), 1);
        let assignment = body.find("l8 = option::some<u64>(l7)").unwrap();
        let unwind = body.find("vector::is_empty<FloorSearchFrame>").unwrap();
        assert!(assignment < unwind, "Search result must be assigned BEFORE the shared unwind");
        // The policy still rejects duplicated or missing operations; no special
        // coverage exemption was introduced for this module or loop shape.
        let duplicate = source.replace(
            "l8 = option::some<u64>(l7);",
            "option::none<u64>(); l8 = option::some<u64>(l7);",
        );
        assert_ne!(duplicate, source);
        assert!(!inspect_bytecode(&module, &bytes, &duplicate).known_instruction_coverage);
        let missing = source.replace("l8 = option::some<u64>(l7);", "");
        assert!(!inspect_bytecode(&module, &bytes, &missing).known_instruction_coverage);
    }

    #[test]
    fn rendered_write_ref_counter_handles_multiline_conditional_lvalues() {
        let source = r#"
            fun update(target: &mut u64, other: &mut u64, value: u64) {
                *target = value;
                let read = *(if (value > 0) {
                    target
                } else {
                    other
                });
                let product = value * (value + 1);
                let unchanged = *target == product;
                *(if (value > 0) {
                    target
                } else {
                    other
                }) = read
            }
        "#;

        assert_eq!(rendered_write_ref_count(source), 2);
    }

    #[test]
    fn graphql_module_response_preserves_exact_bytes_and_linkage() {
        let response = json!({
            "data": {
                "object": { "package": {
                    "address": "0x1",
                    "module": {
                        "name": "math",
                        "bytes": "AQIDBA=="
                    },
                    "linkage": [{
                        "originalId": "0x1",
                        "upgradedId": "0x1",
                        "version": 25
                    }]
                } }
            }
        });

        let (bytes, linkage) =
            decode_graphql_module_response(response, "0x1", "math").expect("response must decode");
        assert_eq!(bytes, [1, 2, 3, 4]);
        assert_eq!(linkage[0]["version"], 25);
    }

    #[test]
    fn graphql_errors_fail_closed_before_decompilation() {
        let response = json!({
            "data": null,
            "errors": [{ "message": "upstream unavailable" }]
        });

        let error = decode_graphql_module_response(response, "0x1", "math")
            .expect_err("GraphQL errors must not produce bytecode");
        assert_eq!(error, "Sui GraphQL error: upstream unavailable");
    }

    #[test]
    fn graphql_rejects_upgrade_substitution() {
        let response = json!({"data": {"object": {"package": {
            "address": "0x2", "module": {"name": "session", "bytes": "AQID"}
        }}}});
        assert!(decode_graphql_module_response(response, "0x1", "session")
            .unwrap_err().contains("Package address mismatch"));
    }

    #[test]
    fn equal_function_counts_do_not_hide_wrong_symbols() {
        let bytes = BASE64.decode(TREASURY_MODULE).unwrap();
        let module = CompiledModule::deserialize_with_defaults(&bytes).unwrap();
        let (source, _) = decompile_verified_bytecode(&bytes).unwrap();
        let changed = source.replace("fun destroy(", "fun unrelated(");
        assert_ne!(source, changed);
        assert!(inspect_bytecode(&module, &bytes, &changed).audit_warnings.iter()
            .any(|warning| warning.contains("function symbols mismatch")));
    }

    #[test]
    fn exact_ac55_has_only_original_modules_and_valid_register_names() {
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/exact-ac55.json")).unwrap();
        let modules = fixture["data"]["object"]["package"]["modules"]["nodes"].as_array().unwrap();
        assert_eq!(modules.iter().map(|m| m["name"].as_str().unwrap()).collect::<Vec<_>>(), ["ll", "session"]);
        for m in modules {
            let bytes = BASE64.decode(m["bytes"].as_str().unwrap()).unwrap();
            let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
            assert!(verification.audit_warnings.is_empty());
            assert!(!source.contains("reg_1 :"));
            if m["name"] == "session" {
                assert_eq!(verification.function_count, 20);
                assert!(!source.contains("fun start_grid"));
                assert!(source.contains("let mut l11"));
                assert!(!source.contains("reg_15 :"));
            } else { assert_eq!(verification.function_count, 8); }
        }
    }

    #[test]
    fn efbfd_discard_and_enum_regressions() {
        for fixture in [
            include_str!("../tests/fixtures/efbfd-root.json"),
            include_str!("../tests/fixtures/efbfd-dependency.json"),
        ] {
            let value: Value = serde_json::from_str(fixture).unwrap();
            for node in value["data"]["object"]["package"]["modules"]["nodes"].as_array().unwrap() {
                let name = node["name"].as_str().unwrap();
                if ![
                    "channel",
                    "fee_collector",
                    "set",
                    "vaa",
                    "state",
                    "package_utils",
                ]
                .contains(&name)
                {
                    continue;
                }
                let bytes = BASE64.decode(node["bytes"].as_str().unwrap()).unwrap();
                let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
                assert!(verification.audit_warnings.is_empty());
                if name == "fee_collector" { assert!(source.contains("let _ = x2_balance::join")); }
                if name == "channel" {
                    assert!(source.contains("Channel::RealTime =>"));
                    assert!(!source.contains("Channel::RealTime {}"));
                }
                if name == "package_utils" {
                    let body=source.split("fun set_commited_package(").nth(1).unwrap().split("\n}").next().unwrap();
                    let binding=body.lines().find(|line|line.contains(" = dynamic_field::borrow_mut")).expect("Keep effectful LHS reference evaluation before RHS call").trim();
                    let name=binding.strip_prefix("let ").unwrap().split(" = ").next().unwrap();
                    assert!(body.contains(&format!("*(&mut {name}.package) = x2_package::upgrade_package(l1)")));
                }
            }
        }
    }

    #[test]
    fn authority_project_preserves_keyword_field_names() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/authority-project.json")).unwrap();
        let mut modules = 0;
        let mut authority_seen = false;
        for package in fixture["packages"].as_array().unwrap() {
            for node in package["chain"]["data"]["object"]["package"]["modules"]["nodes"].as_array().unwrap() {
                let bytes = BASE64.decode(node["bytes"].as_str().unwrap()).unwrap();
                let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
                assert!(verification.audit_warnings.is_empty());
                if node["name"] == "authority" && package["package"]["id"] == "0x4e2df80a5e2fd0392878298c51ce15164222111ccea05504b9291b158f552677" {
                    authority_seen = true;
                    assert!(source.contains("`for`: ID"), "Keep the original field name in the struct layout");
                    assert!(source.contains("`for`: reg_"), "Escape destructuring fields");
                    assert!(source.contains(".`for`"), "Escape field access");
                    assert!(source.contains("fun `for`<"), "Escape function definitions without renaming");
                    assert!(!source.contains(" for:"));
                }
                modules += 1;
            }
        }
        assert!(authority_seen);
        assert_eq!(modules, 37);
    }

    #[test]
    fn quoted_function_names_still_count_as_calls() {
        assert_eq!(rendered_call_counts("authority::`for`<T0, T1>(cap); helper::`match`(v);"), (2, 1));
        assert_eq!(rendered_call_counts("authority::`for`<vector<u8>>(cap)"), (1, 1));
        let (n, bodies) = rendered_function_sections("module 0x1::`fun`; public struct Cap { `fun`: u64 } public fun `fun`() { 0x1::`fun`::`fun`(); }");
        assert_eq!(n, 1);
        assert_eq!(rendered_call_counts(&bodies), (1, 0));
    }

    #[test]
    fn keyword_collisions_preserve_symbols_and_coverage() {
        let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/authority-project.json")).unwrap();
        let package = fixture["packages"].as_array().unwrap().iter().find(|p|
            p["package"]["id"] == "0x4e2df80a5e2fd0392878298c51ce15164222111ccea05504b9291b158f552677").unwrap();
        let bytes = BASE64.decode(package["chain"]["data"]["object"]["package"]["modules"]["nodes"][0]["bytes"].as_str().unwrap()).unwrap();
        for keyword in ["abort", "acquires", "as", "break", "const", "continue", "copy",
            "else", "false", "fun", "friend", "if", "let", "loop", "module", "move", "native",
            "public", "return", "struct", "true", "use", "while", "mut", "enum", "type", "match", "for"] {
            let mut module = CompiledModule::deserialize_with_defaults(&bytes).unwrap();
            let name = module.identifiers.iter_mut().find(|s| s.as_str() == "for").unwrap();
            *name = keyword.parse().unwrap();
            let mut renamed = vec![];
            module.serialize_with_version(module.version, &mut renamed).unwrap();
            let (source, verification) = decompile_verified_bytecode(&renamed).unwrap_or_else(|e| panic!("{keyword}: {e}"));
            assert!(verification.audit_warnings.is_empty(), "{keyword}");
            assert!(source.contains(&format!("`{keyword}`: ID")), "{keyword}");
            assert!(source.contains(&format!("fun `{keyword}`<")), "{keyword}");
        }
    }

    #[test]
    fn optimizer_project_retains_every_module_and_terminal_loop_path() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/optimizer-project.json")).unwrap();
        let mut modules = 0;
        for package in fixture["packages"].as_array().unwrap() {
            for node in package["chain"]["data"]["object"]["package"]["modules"]["nodes"]
                .as_array()
                .unwrap()
            {
                let bytes = BASE64.decode(node["bytes"].as_str().unwrap()).unwrap();
                let (source, verification) = decompile_verified_bytecode(&bytes).unwrap();
                assert!(verification.audit_warnings.is_empty());
                assert!(!source.contains("goto 'label_"));
                assert!(!source.contains("Did not structure and emit blocks"));
                if node["name"] == "optimizer" {
                    assert_eq!(verification.function_count, 218);
                    let body = source
                        .split("fun loaded_reversal_point(")
                        .nth(1)
                        .unwrap()
                        .split("\n}")
                        .next()
                        .unwrap();
                    assert!(body.contains("optimizer::f6("));
                    assert!(body.contains("l1 +"), "Keep the terminal returned amount");
                    assert!(!source.contains("= &l100 - l11"));
                    assert!(!source.contains("= &l100 + l11"));
                }
                modules += 1;
            }
        }
        assert_eq!(modules, 37);
    }

    #[test]
    fn range_fixture_is_verified_and_decompiled_from_exact_bytecode() {
        let (source, verification) =
            decompile_verified_bytecode(RANGE_MODULE).expect("range fixture must decompile");
        assert_eq!(
            verification.bytecode_sha256,
            "01fcc922e020212d6d152ed7b00501569efe5c344c2f2f685799d96479414326"
        );
        assert!(verification.bytecode_verified);
        assert_eq!(verification.audit_policy, "fail-closed-v1");
        assert!(verification.source_view_generated);
        assert!(verification.known_instruction_coverage);
        assert!(verification.control_flow_fully_structured);
        assert!(verification.audit_warnings.is_empty());
        assert!(verification.function_count >= 10);
        assert!(verification.instruction_count > 100);
        assert!(verification.abort_count > 0);
        assert!(verification.branch_count > 0);
        assert!(verification.generic_call_count > 0);
        assert!(verification.write_ref_count > 0);
        assert!(source.contains("fun play_internal"));
        // Conditional aborts must remain visible even when the structurer keeps them as
        // explicit `if (...) { abort ... }` blocks instead of recovering `assert!`.
        assert!(source.contains("abort 13836748378316996621u64"));
        assert!(source.contains("loop {"));
        assert!(source.contains("*(&mut l14.min_stake) = l1"));
        // The negation may be captured to preserve the original evaluation point.
        if !source.contains("is_new: !(l12)") {
            let binding=source.lines().find(|line|line.contains(" = !(l12);")).unwrap().trim();
            let name=binding.strip_prefix("let ").unwrap().split(" = ").next().unwrap();
            assert!(source.contains(&format!("is_new: {name}")));
        }
        assert!(source.contains("type_name::with_defining_ids<T0>()"));
        assert!(source.contains("core::assert_is_manager<Range>"));
        assert!(
            source.contains("dynamic_object_field::exists_with_type<TypeName, Parameters<T0>>")
        );
        assert!(source.contains("event::emit<RangeParametersSetEvent<T0>>"));
    }

    #[test]
    fn audit_policy_rejects_incomplete_output_instead_of_returning_source() {
        let (source, mut verification) =
            decompile_verified_bytecode(RANGE_MODULE).expect("range fixture must decompile");
        verification.known_instruction_coverage = false;
        verification
            .audit_warnings
            .push("synthetic coverage regression".to_owned());

        let error = enforce_audit_policy(source, verification)
            .expect_err("incomplete output must fail closed");
        assert!(error.starts_with("AUDIT_UNSAFE:"));
        assert!(error.contains("synthetic coverage regression"));
    }

    #[test]
    fn discarded_burn_result_keeps_the_effectful_call() {
        let bytecode = BASE64
            .decode(TREASURY_MODULE)
            .expect("on-chain treasury module fixture must be valid base64");
        let (source, verification) =
            decompile_verified_bytecode(&bytecode).expect("treasury fixture must decompile");

        assert!(verification.bytecode_verified);
        assert_eq!(verification.audit_policy, "fail-closed-v1");
        assert!(verification.known_instruction_coverage);
        assert!(verification.control_flow_fully_structured);
        assert!(verification.audit_warnings.is_empty());
        assert_eq!(verification.function_count, 5);
        assert!(
            source.contains("coin::burn<TREASURY>(l0, l1)"),
            "destroy must retain its effectful burn call:\n{source}"
        );
        assert!(
            !source.contains(
                "public entry fun destroy(l0: &mut TreasuryCap<TREASURY>, l1: Coin<TREASURY>) {}"
            ),
            "destroy must not be rendered with an empty body:\n{source}"
        );
    }

    #[test]
    fn coverage_scanner_handles_friend_assert_write_ref_and_ability_syntax() {
        let source = r#"
            module 0x1::coverage;

            public(friend) fun version(): u64 {
                return 1u64
            }

            public(friend) entry fun update<T: key + store>(target: &mut u64, value: u64) {
                assert!(value > 0u64, 7u64);
                *target = value;
                *(table::borrow_mut<u64, u64>(&mut table, value)) = value + 1u64
            }
        "#;

        let (function_count, bodies) = rendered_function_sections(source);
        assert_eq!(function_count, 2);
        assert_eq!(bodies.matches("assert!(").count(), 1);
        assert_eq!(
            bodies
                .lines()
                .filter(|line| line.trim_start().starts_with('*') && line.contains(" = "))
                .count(),
            2
        );
        assert_eq!(
            bodies.matches(" + ").count(),
            1,
            "the `key + store` ability constraint is outside the function body"
        );
    }
}
