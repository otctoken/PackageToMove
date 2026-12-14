import type { AnalyzeResult, DecompileMetadata, PackageResult } from "./types";
import { planDependencies } from "./dependency-resolution";
import { buildFramework, frameworkDependency, frameworkPackageName, skipSystemDecompilation } from "./system-addresses";
import { relocateMove, rootModuleIdentities } from "./relocate-move";
import { projectVerifier } from "./project-verifier";
import { adaptFriendSyntax } from "./friend-compatibility";
import { moveAclReader } from "./move-acl-reader";

export type ExportMode = "audit" | "new-package";

const packageName = (id: string) => /^0x0*1$/.test(id) ? "MoveStdlib" :
  /^0x0*2$/.test(id) ? "Sui" : `Package_${id.slice(2)}`;

function buildSelection(available: PackageResult[], rootId: string) {
  if (skipSystemDecompilation(rootId)) throw new Error("0x1～0x8 系统地址已跳过反编译，不导出源码项目");
  const byId = new Map(available.map(p => [p.id, p]));
  const { wanted, choices, truncated } = planDependencies(rootId, id => byId.get(id));
  if (truncated) throw new Error("依赖图超过限制，无法导出完整 Move 项目");
  const packages: PackageResult[] = [];
  for (const target of wanted.values()) {
    if (skipSystemDecompilation(target.id)) continue;
    const pkg = byId.get(target.id);
    if (!pkg || pkg.status !== "ok" || !pkg.modules.length) throw new Error(`依赖包 ${target.id} 不完整，无法导出完整 Move 项目`);
    if (target.version && pkg.version !== target.version) {
      throw new Error(`依赖 ${target.id} 版本冲突：最高请求版本为 ${target.version}，实际读取 ${pkg.version ?? "未知"}`);
    }
    if (pkg.chainId && byId.get(rootId)?.chainId && pkg.chainId !== byId.get(rootId)?.chainId) {
      throw new Error(`依赖 ${target.id} 链标识不匹配`);
    }
    packages.push(pkg);
  }
  return { packages, choices };
}

export function projectPackages(result: AnalyzeResult, rootId: string): PackageResult[] {
  return buildSelection(result.packages, rootId).packages;
}

export function moveProjectFiles(
  network: string,
  packages: PackageResult[],
  sources: Record<string, string>,
  metadata: Record<string, DecompileMetadata>,
  mode: ExportMode = "audit",
) {
  if (!packages.length) throw new Error("没有可导出的包");
  const selection = buildSelection(packages, packages[0].id);
  packages = selection.packages;
  if (!["mainnet", "testnet", "devnet"].includes(network)) throw new Error("Invalid network");
  const root = packages[0];
  const newPackage = mode === "new-package";
  const rootIdentities = newPackage ? rootModuleIdentities(Object.fromEntries(root.modules.map(m =>
    [m.name, sources[`${root.id}::${m.name}`] ?? ""]))) : new Set<string>();
  const files: Record<string, string> = {};
  const manifest: unknown[] = [];
  const expectedOrigins = new Map<string, string>();
  for (const p of packages) for (const origin of Object.values(p.dependencyOriginalIds ?? {})) {
    const selected = selection.choices.get(origin);
    if (selected) expectedOrigins.set(selected.id, origin);
  }
  for (const pkg of packages) {
    if (skipSystemDecompilation(pkg.id)) {
      throw new Error("系统依赖不应加入反编译任务");
    }
    if (!/^0x[0-9a-f]{64}$/.test(pkg.id)) throw new Error("Invalid package path");
    const prefix = pkg.id === root.id ? "" : `dependencies/${pkg.id}/`;
    // Prefer 2024 when the original call graph can regenerate the *entire*
    // friend table. Otherwise retain explicit declarations in legacy syntax.
    // This is only edition selection; the compiled binary ACL remains mandatory.
    const moduleInputs = pkg.modules.map(m => {
      const key = `${pkg.id}::${m.name}`;
      return { syntax: sources[key] ? adaptFriendSyntax(sources[key]) : undefined,
        verification: metadata[key]?.verification };
    });
    const callsKnown = moduleInputs.every(m => m.syntax &&
      Array.isArray(m.verification?.friendFunctions) && Array.isArray(m.verification?.calledFunctions));
    const needsExplicitFriends = moduleInputs.some(m => {
      if (!m.syntax?.changed) return false;
      if (!callsKnown) return true;
      const functions = new Set(m.verification!.friendFunctions!);
      const callers = moduleInputs.filter(c => c.syntax!.moduleId !== m.syntax!.moduleId &&
        c.verification!.calledFunctions!.some(f => functions.has(f))).map(c => c.syntax!.moduleId).sort();
      return JSON.stringify(callers) !== JSON.stringify(m.syntax.expectedFriends);
    });
    const preserveFriends = needsExplicitFriends
      && pkg.modules.every(m => Boolean(metadata[`${pkg.id}::${m.name}`]?.legacySource));
    const edition = preserveFriends ? 'legacy' : '2024';
    const resolvedId = (id: string) => selection.choices.get(pkg.dependencyOriginalIds?.[id] ?? id)!.id;
    const deps = [...new Set(pkg.dependencies.map(resolvedId))].flatMap((id) => {
      const name = frameworkPackageName(id);
      if (name) return name === "std" || name === "sui" ? [] : [frameworkDependency(name)];
      if (skipSystemDecompilation(id)) return [];
      const path = pkg.id === root.id ? `dependencies/${id}` :
        id === root.id ? "../.." : `../${id}`;
      // Local dependencies use exactly their declared package name. The Move
      // package manager rejects rename-from when it does not rename anything.
      return [`${packageName(id)} = { local = "${path}" }`];
    });
    files[`${prefix}Move.toml`] = [
      "# Reconstructed project. See manifest.json for provenance and verification limits.",
      "[package]", `name = "${packageName(pkg.id)}"`, `edition = "${edition}"`,
      'implicit-dependencies = false',
      ...(newPackage && pkg.id === root.id ? [] : [`published-at = "${pkg.id}"`]),
      "", "[dependencies]", frameworkDependency("std"), frameworkDependency("sui"), ...deps, "",
    ].join("\n");
    const moduleAddresses = new Set<string>();
    const modules = pkg.modules.map((mod) => {
      if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(mod.name)) throw new Error("Invalid module path");
      const key = `${pkg.id}::${mod.name}`;
      const source = sources[key];
      const verification = metadata[key]?.verification;
      if (!source || metadata[key]?.fallback || metadata[key]?.engine !== "rust-move-decompiler" ||
          verification?.canonicalInput !== "sui-chain-bytecode" ||
          verification?.auditPolicy !== "fail-closed-v1" || !verification.sourceViewGenerated ||
          !verification?.knownInstructionCoverage ||
          !verification.bytecodeVerified || !verification.controlFlowFullyStructured ||
          verification.auditWarnings.length || !mod.bytecodeSha256 ||
          verification.bytecodeSha256 !== mod.bytecodeSha256) {
        throw new Error(`未验证模块 ${key}，取消导出`);
      }
      const file = `${prefix}sources/${mod.name}.move`;
      const relocated = newPackage && pkg.id === root.id;
      const compatibility = adaptFriendSyntax(source);
      moduleAddresses.add(compatibility.moduleId.split("::")[0]);
      const buildSource = preserveFriends ? metadata[key].legacySource! : compatibility.source;
      if (preserveFriends) {
        const retained = adaptFriendSyntax(buildSource, true);
        if (retained.moduleId !== compatibility.moduleId || JSON.stringify(retained.expectedFriends) !== JSON.stringify(compatibility.expectedFriends)) {
          throw new Error(`Legacy source changed original friend identity: ${key}`);
        }
      }
      files[file] = relocated ? relocateMove(buildSource, rootIdentities, packageName(root.id)) : buildSource;
      if (preserveFriends) files[file] = '// Legacy edition rendering preserves the original explicit friend ACL.\n' + files[file];
      else if (compatibility.changed) files[file] = '// BUILD ADAPTER: audit source and exact friend ACL are retained in audit/ and manifest.json.\n' + files[file];
      const auditSourceFile = `${prefix}audit/sources/${mod.name}.move`;
      files[auditSourceFile] = source;
      const bytecodeBase64 = metadata[key]?.bytecodeBase64;
      const originalBytecodeFile = bytecodeBase64 ? `${prefix}bytecode/${mod.name}.mv.base64` : undefined;
      if (originalBytecodeFile) files[originalBytecodeFile] = bytecodeBase64!;
      const buildIdentity = (id: string) => relocated && rootIdentities.has(id) ?
        `0x${'0'.repeat(64)}::${id.split('::')[1]}` : id;
      if (mod.disassembly) files[`${prefix}bytecode/${mod.name}.mv.disasm`] = mod.disassembly;
      return { name: mod.name, file, auditSourceFile, originalBytecodeFile, relocated,
        friendSyntaxAdapted:!preserveFriends && compatibility.changed, sourceEdition:edition,
        explicitFriendPermissionsPreserved:preserveFriends, compiledModuleId:buildIdentity(compatibility.moduleId),
        expectedCompiledFriends:compatibility.expectedFriends.map(buildIdentity).sort(),
        verificationAppliesTo: "auditSourceFile", verification };
    });
    if (moduleAddresses.size !== 1) throw new Error(`包 ${pkg.id} 的原始模块地址不唯一，无法确定发布依赖身份`);
    const originalId = [...moduleAddresses][0];
    const expected = expectedOrigins.get(pkg.id);
    if (expected && expected !== originalId) throw new Error(`依赖 ${pkg.id} 字节码原始地址与 linkage 不一致`);
    // Live chain identity is preferred (required for resetting devnets). The
    // stable official IDs keep older saved mainnet/testnet analyses usable.
    const chainId = pkg.chainId ?? ({mainnet:'35834a8a',testnet:'4c78adac'} as Record<string,string>)[network];
    if (network === 'devnet' && chainId && /^[0-9a-f]{8}$/.test(chainId)) {
      files[`${prefix}Move.toml`] += `\n[environments]\ndevnet = "${chainId}"\n`;
    }
    if (!(newPackage && pkg.id === root.id) && chainId && /^[0-9a-f]{8}$/.test(chainId) &&
        pkg.version && /^[1-9][0-9]*$/.test(pkg.version)) {
      files[`${prefix}Published.toml`] = [
        '# Reconstructed chain identity only; original toolchain and upgrade capability are unknown.',
        `[published.${network}]`, `chain-id = "${chainId}"`, `published-at = "${pkg.id}"`,
        `original-id = "${originalId}"`, `version = ${pkg.version}`, '',
      ].join('\n');
    }
    manifest.push({ packageId: pkg.id, originalId, chainId:chainId ?? null, version: pkg.version, digest: pkg.digest,
      dependencies: pkg.dependencies, declaredDependencyVersions: pkg.dependencyVersions,
      skippedSystemDependencies: pkg.dependencies.filter(skipSystemDecompilation).map(id => ({
        id, declaredVersion: pkg.dependencyVersions?.[id] ?? null,
        buildResolution: frameworkPackageName(id) ? "pinned-framework" : "excluded-address-not-a-configured-package",
      })),
      declaredDependencyOriginalIds: pkg.dependencyOriginalIds,
      resolvedDependencyIds: Object.fromEntries(pkg.dependencies.map(id => [id, resolvedId(id)])),
      resolvedDependencyVersions: Object.fromEntries(pkg.dependencies.map((id) =>
        [id, packages.find((p) => p.id === resolvedId(id))?.version])), modules });
  }
  files["manifest.json"] = JSON.stringify({ network, rootPackage: root.id,
    exportMode: mode,
    originalProjectRecovered: false, historicalBuildEnvironmentRecovered: false,
    relocation: newPackage ? {alias:packageName(root.id), originalModules:[...rootIdentities],
      addressLiteralsPreserved:true, dependencyAddressesPreserved:true} : null,
    publishVerified: false, businessTestsVerified: false,
    packageResolution: "highest-requested-version-per-original-id-v1", generatedAt: new Date().toISOString(),
    systemDependencyPolicy: "pinned-official-build-framework", buildFramework,
    buildVerified: false, semanticEquivalenceVerified: false, packages: manifest }, null, 2);
  files["README.md"] = `# Reconstructed Move project

Root package: ${root.id} (${network}). All package IDs refer to exact chain objects.

Export mode: ${mode}.
${newPackage ? `The ROOT package is prepared as a NEW package using its package-name address.
Its old published-at is removed. audit/sources/ retains the original source view.
Only module/type/call paths owned by the root are relocated, not address literals,
strings, comments, access control, or existing dependency package addresses.
Existing objects and capabilities do not migrate; init will run again on publish.
Hardcoded IDs, type-name comparisons, external package expectations and init
preconditions require manual review. No semantic-equivalence or publish claim is made.
Third-party dependencies remain existing packages, NOT copies to publish anew.
Network-scoped Published.toml files retain both their original bytecode identity
and exact published package object. Validate linkage before root publication.` :
`This is an audit-only project retaining original addresses, not a new publication.`}

Root modules are in sources/. Dependencies are separate local packages in
dependencies/<package-id>/sources/, each with its own Move.toml. Merging them into
the root sources/ would change package ownership and publication semantics.

FRIEND COMPATIBILITY: packages with friend declarations use legacy edition when
all their modules can be rendered in that syntax from the same decompiled AST.
This retains explicit friend declarations and public(friend), including unused
permissions. Modern-only packages retain the marked 2024 BUILD ADAPTER and still
must pass the exact compiled permission check. No missing/added friend is accepted,
including empty modules. Unsupported cases remain failures rather than being certified.
The original view stays in audit/sources/ and dependencies/<id>/audit/sources/.
verify.mjs compares EVERY recompiled module's friend list with the original list.
It records missingFriends and addedFriends in validation.json and exits nonzero
on any difference. --require-exact-metadata remains accepted; exact is now default.
This does not establish semantic equivalence or upgrade compatibility.
Addresses 0x1 through 0x8 are excluded from decompilation. The build pins std,
sui and any sui_system dependency to the official ${buildFramework.release}
framework commit ${buildFramework.revision}. 0x5..0x8 are
objects, not packages. No package mapping is invented for 0x4.
For each remaining dependency lineage the build uses the highest version requested
in this project's linkage graph. Each parent records both its declared and resolved
dependency versions in manifest.json. Read those fields when auditing a historical call.
Toolchain-resolved
framework sources are NOT asserted to match those historical versions. Retain
the generated Move.lock and verify dependency compatibility before deployment.

Run locally with a compatible Sui CLI:

    node verify.mjs

This runs sui move build, the friend-table checks described above, and sui move test; it writes build.log/test.log and
validation.json, and exits nonzero on failure. It NEVER publishes or upgrades.
In new-package mode it also generates publish-input.json offline with
--dump-bytecode-as-base64 --no-tree-shaking, checking that only root modules and
the expected existing dependencies are included. This does not execute a publish.
Add business tests under tests/. Zero tests do not establish correct behavior.
Validation results apply only to the hashed local inputs, not future edits.

Original-address exports also report how many rebuilt modules have identical bytes.
To compare each function before the test build, use the local Rust checker built
from PackageToMove with cargo build --locked --bin compare_project.

    node verify.mjs --compare-project <path-to-compare_project>

Add --require-exact-bytecode to require the same module sets and CompiledModule
values at the original addresses. See validation.json and instruction-comparison.json.
The paired instruction model excludes gas, resource limits and historical dependencies.
Run Sui source verification separately for publication metadata and dependency linkage.

The download gate checks bytecode verification and source coverage; it is not a
compiler or a proof of semantic equivalence. Build/test results are not asserted
by this archive. On-chain bytecode does not contain the author's test-only code.
Native framework functions may require the matching official framework sources.

This archive is not automatically deployable: a new deployment has a new
package/type identity. Before deploying, review compiler output,
dependency linkage, object compatibility and test results. No transaction is sent.
`;
  files["verify.mjs"] = projectVerifier;
  files["move-acl.mjs"] = moveAclReader;
  files["tests/README.md"] = `# Add application tests here

On-chain bytecode omits the original author's test-only code. No business tests
are invented by this export. Add Move #[test] functions for expected behavior,
abort paths and access control, then run node verify.mjs from the project root.
An empty test suite is reported as zero tests, never as verified business logic.
`;
  return files;
}
