/** Full-package regression for any fixture whose dependencies are system packages.
 * Never filters module/function names or fabricates callers. Builds both export
 * modes and compares ALL original-address functions, without claiming equivalence.
 */
import assert from 'node:assert/strict';
import {copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync} from 'node:fs';
import {dirname, join, resolve} from 'node:path';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {moveProjectFiles} from '../lib/move-project';
import {skipSystemDecompilation} from '../lib/system-addresses';
import type {DecompileMetadata, PackageResult} from '../lib/types';

const fixturePath=process.argv[2];
assert(fixturePath,'Usage: tsx scripts/test-standalone-roundtrip.ts <fixture.json> [new-output-directory]');
const input=readFileSync(fixturePath,'utf8'), fixture=JSON.parse(input), p=fixture.data.object.package;
const network=fixture.network ?? 'mainnet';
assert(['mainnet','testnet','devnet'].includes(network),'Unsupported fixture network');
assert(p.modules.nodes.length>0,'Empty fixture');
for(const dependency of p.linkage) {
  assert(skipSystemDecompilation(dependency.upgradedId),
    'This runner requires a complete standalone package; use the multi-package runner for ordinary dependencies');
}
mkdirSync('.research',{recursive:true});
const output=process.argv[3]?resolve(process.argv[3]):mkdtempSync(resolve('.research/standalone-roundtrip-'));
if(process.argv[3])assert(!existsSync(output),'Choose a new output directory');
mkdirSync(output,{recursive:true});
const binary=(name:string)=>resolve(process.env.MOVE_CHECKER_BIN_DIR || 'target/debug',name+(process.platform==='win32'?'.exe':''));
function run(command:string,args:string[],input?:string) {
  const result=spawnSync(command,args,{input,encoding:'utf8',timeout:900000,maxBuffer:64*1024*1024});
  assert.equal(result.status,0,result.error?.message || result.stderr+result.stdout);
  return result.stdout;
}
const sources:Record<string,string>={}, metadata:Record<string,DecompileMetadata>={};
const modules=run(binary('verify_package'),[],input).split(/\r?\n/).filter(l=>l.startsWith('RESULT ')).map(line=>{
  const m=JSON.parse(line.slice(7)), key=`${p.address}::${m.name}`;
  const original=p.modules.nodes.find((n:{name:string})=>n.name===m.name);
  assert(original,'Unexpected module');
  const hash=createHash('sha256').update(Buffer.from(original.bytes,'base64')).digest('hex');
  assert.equal(hash,m.verification.bytecodeSha256);
  assert.equal(m.bytecodeBase64,original.bytes);
  sources[key]=m.source;
  metadata[key]={engine:'rust-move-decompiler',fallback:false,verification:m.verification,bytecodeBase64:m.bytecodeBase64,legacySource:m.legacySource};
  return {name:m.name,source:'',disassembly:null,functionCount:m.verification.functionCount,structCount:0,bytecodeSha256:hash};
});
assert.equal(modules.length,p.modules.nodes.length);
assert.equal(new Set(modules.map(m=>m.name)).size,modules.length);
const pkg:PackageResult={id:p.address,shortId:p.address,version:String(p.version),digest:p.digest,
  depth:0,status:'ok',modules,dependencies:p.linkage.map((d:{upgradedId:string})=>d.upgradedId),
  dependencyVersions:Object.fromEntries(p.linkage.map((d:{upgradedId:string;version:number})=>[d.upgradedId,String(d.version)]))};
for(const mode of ['audit','new-package'] as const) {
  const project=join(output,mode),files=moveProjectFiles(network,[pkg],sources,metadata,mode);
  assert.equal(Object.keys(files).filter(f=>/^sources\/.*\.move$/.test(f)).length,modules.length);
  assert.equal(Object.keys(files).filter(f=>f.endsWith('.mv.base64')).length,modules.length);
  for(const [name,text] of Object.entries(files)) {
    const path=join(project,name);mkdirSync(dirname(path),{recursive:true});writeFileSync(path,text);
  }
  const args = mode === 'audit' ? ['--compare-project', binary('compare_project')] : [];
  console.log(run(process.execPath,[join(project,'verify.mjs'), ...args]));
  const validation=JSON.parse(readFileSync(join(project,'validation.json'),'utf8'));
  assert.equal(validation.validationPassed,true);
  assert.equal(validation.friendAclPassed,true);
  assert.equal(validation.friendTablesIdentical,true);
  assert.equal(validation.businessTestsVerified,false);
  assert.equal(validation.publishInputGenerated,mode==='new-package');
  if (mode === 'new-package') {
    assert.equal(validation.auditBytecode, null);
    assert.equal(validation.instructionComparison, null);
  }
}
const audit=join(output,'audit');
const validation=JSON.parse(readFileSync(join(audit,'validation.json'),'utf8'));
const {summary, details, checkerSha256}=validation.instructionComparison;
assert.equal(checkerSha256,createHash('sha256').update(readFileSync(binary('compare_project'))).digest('hex'));
assert.equal(summary.rawBytecodeIdenticalModules,validation.auditBytecode.rawBytecodeIdenticalModules);
assert.equal(summary.moduleSetsMatch,true);
assert.equal(JSON.parse(readFileSync(join(audit,details),'utf8')).length,summary.functions);
copyFileSync(join(audit,details),join(output,'instruction-comparison.json'));
writeFileSync(join(output,'instruction-summary.json'),JSON.stringify(summary,null,2));
assert.equal(summary.modules,modules.length);
assert.equal(summary.functions,modules.reduce((n,m)=>n+m.functionCount,0));
assert.equal(summary.unverifiedBodies,0);
assert.equal(summary.semanticEquivalenceProven,false);
console.log(`${summary.modules} modules / ${summary.functions} functions: both full exports build; all functions compared under ${summary.instructionModel}. No transactions sent. ${output}`);
