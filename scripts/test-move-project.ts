import assert from "node:assert/strict";
import { moveProjectFiles, projectPackages } from "../lib/move-project";
import type { AnalyzeResult, DecompileMetadata, PackageResult } from "../lib/types";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { spawnSync } from "node:child_process";
const id = (n: number) => `0x${n.toString(16).padStart(64, "0")}`;
const pkg = (n: number, deps: number[]): PackageResult => ({ id:id(n), shortId:id(n), version:"1",
  digest:"fixture", status:"ok", depth:n===10?0:1, dependencies:deps.map(id),
  modules:[{name:"same_name", source:"", disassembly:null, functionCount:0, structCount:0, bytecodeSha256:"abc"}] });
const root=pkg(10,[11,12]); const dep=pkg(11,[12]); const shared=pkg(12,[]);
const result={packages:[root,dep,shared,pkg(13,[])]} as AnalyzeResult;
const selected=projectPackages(result, root.id);
assert.deepEqual(selected.map((p)=>p.id), [id(10),id(11),id(12)]);
const sources: Record<string,string>={}; const metadata: Record<string,DecompileMetadata>={};
for (const p of selected) {
  const key=`${p.id}::same_name`;
  sources[key]=`module ${p.id}::same_name; public fun value(): u64 { 1 }`;
  metadata[key]={engine:"rust-move-decompiler", fallback:false, verification:{
    bytecodeSha256:"abc", knownInstructionCoverage:true, bytecodeVerified:true,
    controlFlowFullyStructured:true, auditWarnings:[],
    canonicalInput:"sui-chain-bytecode", auditPolicy:"fail-closed-v1", bytecodeSize:1,
    sourceViewGenerated:true, functionCount:0, instructionCount:0, constantCount:0,
    abortCount:0, branchCount:0, backwardBranchCount:0, genericCallCount:0, writeRefCount:0,
  }};
}
const files=moveProjectFiles("mainnet", selected, sources, metadata);
// Select edition for the whole package; preserve permissions under relocation,
// and reject a second rendering whose friend table differs from the audit view.
{
  const fp={...root,dependencies:[],modules:[root.modules[0],{...root.modules[0],name:'ally'}]};
  const a=`${root.id}::same_name`,b=`${root.id}::ally`;
  const fs={ [a]:`module ${a}; friend ${b}; public(friend) fun restricted(): u64 { 1 }`,
    [b]:`module ${b}; public fun run(): u64 { ${a}::restricted() }` };
  const fm={ [a]:{...metadata[a],legacySource:`module ${a} { friend ${b}; public(friend) fun restricted(): u64 { 1 } }`},
    [b]:{...metadata[a],legacySource:`module ${b} { public fun run(): u64 { ${a}::restricted() } }`} };
  const legacy=moveProjectFiles('mainnet',[fp],fs,fm);
  assert.match(legacy['Move.toml'],/edition = "legacy"/);
  assert.match(legacy['sources/same_name.move'],/public\(friend\)/);
  assert.doesNotMatch(legacy['sources/same_name.move'],/public\(package\)/);
  assert.equal(legacy['audit/sources/same_name.move'],fs[a]);
  const relocated=moveProjectFiles('mainnet',[fp],fs,fm,'new-package');
  assert(relocated['sources/same_name.move'].includes(`friend Package_${root.id.slice(2)}::ally;`));
  assert.deepEqual(JSON.parse(relocated['manifest.json']).packages[0].modules[0].expectedCompiledFriends,[id(0)+'::ally']);
  assert.throws(()=>moveProjectFiles('mainnet',[fp],fs,{...fm,[a]:{...fm[a],legacySource:`module ${a} {}`}}),/changed original friend identity/);
  const modern=moveProjectFiles('mainnet',[fp],fs,{...fm,[b]:{...fm[b],legacySource:null}});
  assert.match(modern['Move.toml'],/edition = "2024"/);
  assert.deepEqual(JSON.parse(modern['manifest.json']).packages[0].modules[0].expectedCompiledFriends,[b]);
  const known={
    [a]:{...fm[a],verification:{...fm[a].verification,friendFunctions:[a+'::restricted'],calledFunctions:[]}},
    [b]:{...fm[b],verification:{...fm[b].verification,friendFunctions:[],calledFunctions:[a+'::restricted']}},
  };
  const inferred=moveProjectFiles('mainnet',[fp],fs,known);
  assert.match(inferred['Move.toml'],/edition = "2024"/);
  assert.deepEqual(JSON.parse(inferred['manifest.json']).packages[0].modules[0].expectedCompiledFriends,[b]);
  known[b].verification.calledFunctions=[];
  assert.match(moveProjectFiles('mainnet',[fp],fs,known)['Move.toml'],/edition = "legacy"/);
}
assert.equal(files["sources/same_name.move"], sources[`${root.id}::same_name`]);
assert.ok(files[`dependencies/${dep.id}/sources/same_name.move`]);
assert.match(files["Move.toml"], new RegExp(`local = "dependencies/${dep.id}"`));
assert.match(files[`dependencies/${dep.id}/Move.toml`], new RegExp(`local = "../${shared.id}"`));
assert.equal(JSON.parse(files["manifest.json"]).buildVerified, false);
const fresh = moveProjectFiles("mainnet",selected,sources,metadata,"new-package");
assert.doesNotMatch(fresh["Move.toml"].split("[dependencies]")[0], /published-at/);
assert.equal(fresh['Published.toml'],undefined,'New root must not claim an existing publication');
assert.match(fresh[`dependencies/${dep.id}/Published.toml`], /\[published.mainnet\]/);
assert.ok(fresh[`dependencies/${dep.id}/Published.toml`].includes(`original-id = "${dep.id}"`));
const upgradedSources = {...sources, [`${dep.id}::same_name`]: `module ${id(99)}::same_name;`};
const upgraded = moveProjectFiles("testnet",selected,upgradedSources,metadata,"new-package");
assert.ok(upgraded[`dependencies/${dep.id}/Published.toml`].includes(`published-at = "${dep.id}"`));
assert.ok(upgraded[`dependencies/${dep.id}/Published.toml`].includes(`original-id = "${id(99)}"`));
assert.match(upgraded[`dependencies/${dep.id}/Published.toml`], /\[published.testnet\]/);
assert.doesNotMatch(upgraded[`dependencies/${dep.id}/Published.toml`], /\[published.mainnet\]/);
const devPackages=selected.map(p=>({...p,chainId:'12345678'}));
const devFiles=moveProjectFiles('devnet',devPackages,sources,metadata,'new-package');
assert.match(devFiles['Move.toml'],/devnet = "12345678"/);
assert.match(devFiles[`dependencies/${dep.id}/Published.toml`],/chain-id = "12345678"/);
assert.throws(()=>projectPackages({packages:[devPackages[0],{...devPackages[1],chainId:'87654321'},devPackages[2]]} as AnalyzeResult,root.id),/链标识不匹配/);
assert.match(fresh["sources/same_name.move"], /module Package_/);
assert.equal(fresh["audit/sources/same_name.move"], sources[`${root.id}::same_name`]);
assert.equal(fresh[`dependencies/${dep.id}/sources/same_name.move`], sources[`${dep.id}::same_name`]);
assert.match(fresh[`dependencies/${dep.id}/Move.toml`], /published-at/);
assert.equal(JSON.parse(fresh["manifest.json"]).publishVerified,false);
assert.ok(fresh["verify.mjs"].includes("['build','test']"));
// Invalid comparison modes must fail before invoking Sui or the checker.
{
  const directory = mkdtempSync(join(tmpdir(), "move-compare-options-"));
  try {
    for (const [project, args, message] of [
      [files, ["--require-exact-bytecode"], /Provide --compare-project/],
      [fresh, ["--compare-project", "unused"], /original-address audit export/],
    ] as const) {
      for (const file of ["manifest.json", "verify.mjs", "move-acl.mjs"]) {
        writeFileSync(join(directory, file), project[file]);
      }
      const result = spawnSync(process.execPath, [join(directory, "verify.mjs"), ...args], { encoding: "utf8" });
      assert.equal(result.status, 1);
      assert.match(result.stderr, message);
      const validation = JSON.parse(readFileSync(join(directory, "validation.json"), "utf8"));
      assert.equal(validation.validationPassed, false);
      assert.deepEqual(validation.steps, []);
    }
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}
for (const project of [files,fresh]) {
  for (const [path,content] of Object.entries(project)) {
    if (path.endsWith("Move.toml")) assert.doesNotMatch(content,/rename-from/);
  }
}
// Optional real CLI regression: reproduce the old error, then build both modes.
if (process.argv.includes("--build")) {
  const workspace = mkdtempSync(join(tmpdir(),"move-manifest-regression-"));
  function writeProject(folder:string, project:Record<string,string>) {
    const directory = join(workspace,folder);
    for (const [path,content] of Object.entries(project)) {
      const target = join(directory,path);
      mkdirSync(dirname(target),{recursive:true}); writeFileSync(target,content);
    }
    return directory;
  }
  function build(directory:string) {
    return spawnSync("sui",["move","build","--path",".","--silence-warnings"],
      {cwd:directory,encoding:"utf8",shell:process.platform==="win32",timeout:180000,maxBuffer:8*1024*1024});
  }
  const old = {...files, "Move.toml":files["Move.toml"].replace(
    `local = "dependencies/${dep.id}"`,
    `local = "dependencies/${dep.id}", rename-from = "Package_${dep.id.slice(2)}"`)};
  const failed = build(writeProject("redundant",old));
  assert.notEqual(failed.status,0);
  assert.match((failed.stdout??"")+(failed.stderr??""),/unnecessary[\s\S]*rename-from|already named/);
  for (const [mode,project] of [["audit",files],["new-package",fresh]] as const) {
    const checked = build(writeProject(mode,project));
    assert.equal(checked.status,0,(checked.stdout??"")+(checked.stderr??"")+String(checked.error??""));
    console.log(`${mode}: actual Sui build passed`);
  }
  console.log(`Manifest regression artifacts: ${workspace}`);
}
const withSystems = {...root, dependencies: [...root.dependencies, ...Array.from({length:8},(_,i)=>id(i+1))],
  dependencyVersions: {[id(1)]: "25", [id(2)]: "57"}};
const withoutSystemSources = projectPackages({...result, packages:[withSystems,dep,shared]},root.id);
assert.equal(withoutSystemSources.length, 3);
const systemFiles = moveProjectFiles("mainnet",withoutSystemSources,sources,metadata);
const framework = JSON.parse(systemFiles["manifest.json"]).buildFramework;
assert.match(framework.revision, /^[a-f0-9]{40}$/);
for (const [file, contents] of Object.entries(systemFiles)) {
  if (!file.endsWith("Move.toml")) continue;
  assert.match(contents, /implicit-dependencies = false/);
  for (const name of ["std", "sui", ...(file === "Move.toml" ? ["sui_system"] : [])]) {
    assert.ok(contents.split("\n").some(line => line.startsWith(name + " = { git") && line.includes(framework.revision)));
  }
}
assert.ok(!Object.keys(systemFiles).some(path=>path.startsWith(`dependencies/${id(1)}/`)));
assert.equal(JSON.parse(systemFiles["manifest.json"]).packages[0].skippedSystemDependencies.length,8);
assert.throws(()=>projectPackages(result,id(1)), /跳过/);
root.dependencyVersions = {[dep.id]: "2"};
assert.throws(()=>projectPackages(result,root.id), /版本冲突/);
delete root.dependencyVersions;
{
  const older = id(80);
  const main = {...root, dependencyVersions:{[shared.id]:"10"}, dependencyOriginalIds:{[shared.id]:shared.id}};
  const parent = {...dep, dependencies:[older], dependencyVersions:{[older]:"6"}, dependencyOriginalIds:{[older]:shared.id}};
  const selected = [main,parent,{...shared,version:"10"}];
  for (const mode of ["audit","new-package"] as const) {
    const files = moveProjectFiles("mainnet",selected,sources,metadata,mode);
    const depsToml = files[`dependencies/${parent.id}/Move.toml`];
    assert(depsToml.includes(`local = "../${shared.id}"`));
    assert(!depsToml.includes(older));
    const manifest = JSON.parse(files["manifest.json"]);
    const entry = manifest.packages.find((p:{packageId:string})=>p.packageId===parent.id);
    assert.equal(entry.declaredDependencyVersions[older],"6");
    assert.equal(entry.resolvedDependencyIds[older],shared.id);
    assert.equal(entry.resolvedDependencyVersions[older],"10");
  }
  const wrong = {...main,dependencyOriginalIds:{[shared.id]:id(90)}};
  assert.throws(()=>moveProjectFiles("mainnet",[wrong,{...parent,dependencyOriginalIds:{[older]:id(90)}},selected[2]],sources,metadata),/原始地址/);
}
Object.assign(metadata[`${dep.id}::same_name`], {fallback: true});
assert.throws(()=>moveProjectFiles("mainnet",selected,sources,metadata), /未验证模块/);
metadata[`${dep.id}::same_name`].fallback = false;
delete sources[`${dep.id}::same_name`];
assert.throws(()=>moveProjectFiles("mainnet",selected,sources,metadata), /未验证模块/);
assert.throws(()=>projectPackages({packages:[root]} as AnalyzeResult,root.id), /不完整/);
console.log("Move project export tests passed.");
