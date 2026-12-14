/** Included verbatim in downloads. Runs local checks only, never transactions. */
export const projectVerifier = String.raw`import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync, readdirSync, rmSync } from 'node:fs';
import { dirname, join, resolve, relative, isAbsolute } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { readMoveAcl, compareFriendAcl } from './move-acl.mjs';

const root = dirname(fileURLToPath(import.meta.url));
function digest() {
  const hash = createHash('sha256');
  function visit(dir, relative = '') {
    for (const entry of readdirSync(dir, {withFileTypes:true}).sort((a,b)=>a.name.localeCompare(b.name))) {
      if (['build','.git'].includes(entry.name)) continue;
      if (entry.isSymbolicLink()) throw new Error('Symlinks are not supported');
      const name = relative + entry.name;
      if (entry.isDirectory()) visit(join(dir,entry.name), name+'/');
      else if (entry.name.endsWith('.move') || entry.name.endsWith('.mv.base64') || ['Move.toml','Published.toml','manifest.json'].includes(entry.name)) {
        hash.update(name); hash.update('\0'); hash.update(readFileSync(join(dir,entry.name))); hash.update('\0');
      }
    }
  }
  visit(root); return hash.digest('hex');
}
const report = {startedAt:new Date().toISOString(), inputSha256:null, buildPassed:false,
  validationPassed:false, friendAclPassed:false,
  friendTablesIdentical:null, friendAclDifferences:[],
  auditBytecode:null, instructionComparison:null,
  metadataPolicy:'exact',
  testCommandPassed:false, testCount:null, businessTestsVerified:false,
  publishInputGenerated:false,
  semanticEquivalenceVerified:false, publishVerified:false, steps:[]};
function save() { writeFileSync(join(root,'validation.json'), JSON.stringify(report,null,2)); }
save(); // Invalidate any previous success before running a new check.
try {
  const {values} = parseArgs({options:{
    'require-exact-metadata':{type:'boolean'},
    'compare-project':{type:'string'},
    'require-exact-bytecode':{type:'boolean'},
  }});
  const checker = values['compare-project'];
  const exact = values['require-exact-bytecode'] === true;
  if (checker === '' || (exact && !checker)) throw new Error('Provide --compare-project <path to compare_project>');
  report.inputSha256 = digest();
  const manifest=JSON.parse(readFileSync(join(root,'manifest.json'),'utf8'));
  if (checker && manifest.exportMode !== 'audit') throw new Error('Instruction comparison requires an original-address audit export');
  if (manifest.exportMode === 'new-package') rmSync(join(root,'publish-input.json'),{force:true});
  if (!['mainnet','testnet','devnet'].includes(manifest.network)) throw new Error('Invalid build network');
  for (const phase of ['build','test']) {
    const result = spawnSync('sui', ['move',phase,'--path','.','--silence-warnings','--build-env',manifest.network],
      {cwd:root,encoding:'utf8',shell:process.platform==='win32',timeout:180000,maxBuffer:32*1024*1024});
    const output = (result.stdout || '') + (result.stderr || '');
    writeFileSync(join(root,phase+'.log'),output);
    process.stdout.write(output);
    report.steps.push({phase,exitCode:result.status,error:result.error?.message ?? null});
    if (result.status !== 0 || result.error) throw new Error(phase+' failed; see '+phase+'.log');
    if (phase === 'build') {
      report.buildPassed = true;
      const compiled=new Map();
      function collect(dir) {
        for(const e of readdirSync(dir,{withFileTypes:true})) {
          if(e.isSymbolicLink()) throw new Error('Symlink in build output');
          const path=join(dir,e.name);
          if(e.isDirectory()) collect(path);
          else if(e.name.endsWith('.mv')) {
            const bytes=readFileSync(path);
            const acl=readMoveAcl(bytes);
            acl.sha256=createHash('sha256').update(bytes).digest('hex');
            const previous=compiled.get(acl.moduleId);
            if(previous && previous.sha256!==acl.sha256) throw new Error('Conflicting compiled module identity');
            compiled.set(acl.moduleId,acl);
          }
        }
      }
      collect(join(root,'build'));
      const nodes=[];
      let functions=0;
      if(manifest.exportMode==='audit') report.auditBytecode={modules:0,rawBytecodeIdenticalModules:0,differentModules:[]};
      for(const pkg of manifest.packages) for(const mod of pkg.modules) {
        const actual=compiled.get(mod.compiledModuleId);
        if(!actual) throw new Error('Missing compiled module: '+mod.compiledModuleId);
        if(!mod.originalBytecodeFile) throw new Error('Missing original bytecode for ACL check: '+mod.compiledModuleId);
        const path=resolve(root,mod.originalBytecodeFile), rel=relative(root,path);
        if(rel.startsWith('..')||isAbsolute(rel)) throw new Error('Invalid original bytecode path');
        const bytes=Buffer.from(readFileSync(path,'utf8').trim(),'base64');
        if(createHash('sha256').update(bytes).digest('hex')!==mod.verification.bytecodeSha256) throw new Error('Original bytecode hash mismatch');
        const original=readMoveAcl(bytes);
        if(original.moduleId!==pkg.originalId+'::'+mod.name) throw new Error('Original bytecode identity mismatch');
        if(report.auditBytecode) {
          if(original.moduleId!==mod.compiledModuleId) throw new Error('Audit module address changed');
          report.auditBytecode.modules++;
          if(actual.sha256===mod.verification.bytecodeSha256) report.auditBytecode.rawBytecodeIdenticalModules++;
          else report.auditBytecode.differentModules.push(original.moduleId);
          if(checker) {
            nodes.push({name:mod.name,bytes:bytes.toString('base64')});
            functions+=mod.verification.functionCount;
          }
        }
        const expectedOriginal=mod.expectedCompiledFriends.map(id=>mod.relocated&&id.startsWith('0x'+'0'.repeat(64)+'::') ? pkg.originalId+id.slice(66) : id).sort();
        if(JSON.stringify(original.friends)!==JSON.stringify(expectedOriginal)) throw new Error('Original friend table differs from manifest');
        if(JSON.stringify(actual.friends)!==JSON.stringify(mod.expectedCompiledFriends)) {
          report.friendTablesIdentical=false;
          report.friendAclDifferences.push({module:mod.compiledModuleId,originalFriends:mod.expectedCompiledFriends,compiledFriends:actual.friends,
            missingFriends:mod.expectedCompiledFriends.filter(id=>!actual.friends.includes(id)),
            addedFriends:actual.friends.filter(id=>!mod.expectedCompiledFriends.includes(id))});
        }
        compareFriendAcl(actual,mod.expectedCompiledFriends,original);
      }
      report.friendTablesIdentical=true;
      report.friendAclPassed=true;
      // Test builds may replace the normal bytecode with unpublishable headers.
      // Compare the just-built modules before running any tests.
      if(report.auditBytecode) console.log('Identical module bytes: '+report.auditBytecode.rawBytecodeIdenticalModules+'/'+report.auditBytecode.modules);
      if(checker) {
        const binary=resolve(checker);
        const checkerSha256=createHash('sha256').update(readFileSync(binary)).digest('hex');
        const details='instruction-comparison.json';
        const input='instruction-input.json';
        writeFileSync(join(root,input),JSON.stringify({data:{object:{package:{modules:{nodes}}}}}));
        writeFileSync(join(root,details),'[]');
        const result=spawnSync(binary,[input,'build',details,...(exact?['--require-exact-bytecode']:[])],
          {cwd:root,encoding:'utf8',timeout:900000,maxBuffer:64*1024*1024});
        report.steps.push({phase:'compare',exitCode:result.status,error:result.error?.message ?? null});
        writeFileSync(join(root,'compare.log'),(result.stdout||'')+(result.stderr||''));
        if(result.error || !result.stdout) throw new Error('Instruction comparison failed; see compare.log');
        const summary=JSON.parse(result.stdout);
        report.instructionComparison={checkerSha256,exactRequired:exact,details,summary};
        if(result.status!==0 || summary.modules!==nodes.length || summary.functions!==functions ||
           summary.rawBytecodeIdenticalModules!==report.auditBytecode.rawBytecodeIdenticalModules ||
           summary.moduleSetsMatch!==true || summary.interfacesAndLayoutsMatch!==true ||
           summary.friendTablesIdentical!==true || summary.instructionModelMatched!==true ||
           summary.unverifiedBodies!==0 || summary.normalizedFunctionBodiesIdentical+summary.additionalBodiesMatchedUnderModel!==functions ||
           (exact && summary.exactModuleBytecodeMatch!==true)) {
          throw new Error('Instruction or module comparison failed; see validation.json and '+details);
        }
        console.log('Functions: '+summary.normalizedFunctionBodiesIdentical+' normalized identical, '+
          summary.additionalBodiesMatchedUnderModel+' matched only under the experimental model.');
      }
    }
    else {
      report.testCommandPassed = true;
      const summary = /Total tests:\s*(\d+);\s*passed:\s*(\d+);\s*failed:\s*(\d+)/.exec(output);
      report.testCount = summary ? Number(summary[1]) : null;
    }
    save();
  }
  if (manifest.exportMode === 'new-package') {
    const result = spawnSync('sui',['move','build','--path','.','--silence-warnings','--build-env',manifest.network,
      '--dump-bytecode-as-base64','--no-tree-shaking'],
      {cwd:root,encoding:'utf8',shell:process.platform==='win32',timeout:180000,maxBuffer:32*1024*1024});
    writeFileSync(join(root,'publish-input.log'),(result.stderr || '') + (result.status === 0 ? '' : result.stdout || ''));
    report.steps.push({phase:'publish-input',exitCode:result.status,error:result.error?.message ?? null});
    if(result.status !== 0 || result.error) throw new Error('Offline publish input failed; see publish-input.log');
    const bundle=JSON.parse(result.stdout);
    const own=manifest.packages.find(p=>p.packageId===manifest.rootPackage);
    const actual=bundle.modules.map(bytes=>readMoveAcl(Buffer.from(bytes,'base64')).moduleId).sort();
    const expected=own.modules.map(m=>m.compiledModuleId).sort();
    if(JSON.stringify(actual)!==JSON.stringify(expected)) throw new Error('Publish input must contain only the selected root modules');
    const deps=new Set(bundle.dependencies);
    for(const p of manifest.packages) if(p!==own && !deps.has(p.packageId)) {
      throw new Error('Published dependency identity missing from publish input: '+p.packageId);
    }
    writeFileSync(join(root,'publish-input.json'),JSON.stringify(bundle,null,2));
    report.publishInputGenerated=true;
    console.log('Offline publish input generated for '+actual.length+' root modules; no transaction sent.');
  }
  if (digest() !== report.inputSha256) throw new Error('Sources changed during validation');
  report.validationPassed = true;
  console.log('Build and test commands passed. This is NOT semantic-equivalence or publication verification.');
  if (!report.testCount) console.log('No business test cases were verified. Add tests before publication.');
} catch (error) {
  report.error = String(error);
  console.error(report.error);
  process.exitCode = 1;
} finally { report.finishedAt = new Date().toISOString(); save(); }
`;
