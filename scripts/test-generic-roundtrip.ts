/** Local compiler probe. Rebuild the generated code and require the entire
 * module to match, including definition order and phantom instantiations. */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

mkdirSync('.research', { recursive: true });
const out = process.argv[2] ? resolve(process.argv[2]) : mkdtempSync(resolve('.research/generic-'));
if (process.argv[2]) assert(!existsSync(out), 'Choose a new output directory');
const tool = (name: string) => resolve(process.env.MOVE_CHECKER_BIN_DIR || 'target/debug',
  name + (process.platform === 'win32' ? '.exe' : ''));

function run(command: string, args: string[], input?: string, expected = 0) {
  const shell = process.platform === 'win32' && command === 'sui';
  if (shell) args = args.map(arg => {
    assert(!/["%!\r\n]/.test(arg), 'Unsupported shell expansion in CLI argument');
    return '"' + arg + '"';
  });
  const r = spawnSync(command, args, { input, encoding: 'utf8', shell, timeout: 180000 });
  assert.equal(r.status, expected, r.error?.message || r.stderr + r.stdout);
  return r.stdout;
}

function build(label: string, source: string, extra = false) {
  const dir = join(out, label);
  mkdirSync(join(dir, 'sources'), { recursive: true });
  writeFileSync(join(dir, 'Move.toml'), '[package]\nname = "TypeProbe"\nedition = "2024"\n');
  writeFileSync(join(dir, 'sources/generics.move'), source);
  if (extra) writeFileSync(join(dir, 'sources/extra.move'), 'module 0xaaaa::extra {}');
  run('sui', ['move', 'build', '--path', dir, '--silence-warnings']);
  return join(dir, 'build');
}

const original = build('original', readFileSync('tests/fixtures/generic-constructors.move', 'utf8'));
const bytes = readFileSync(join(original, 'TypeProbe/bytecode_modules/generics.mv')).toString('base64');
const input = JSON.stringify({ data: { object: { package: { modules: { nodes: [{ name: 'generics', bytes }] } } } } });
const fixture = join(out, 'original.json');
writeFileSync(fixture, input);
const result = run(tool('verify_package'), [], input).split(/\r?\n/).find(s => s.startsWith('RESULT '));
assert(result);
const { source, verification } = JSON.parse(result.slice(7));
assert.equal(verification.functionCount, 8);
assert.match(source, /Ticket<vector<T0>>/);
assert.match(source, /Marker<T0>::Data/);
assert.match(source, /Marker::Blank: Marker<T0>/);
assert.match(source, /10u64 < l0/);

function compare(dir: string, status: number) {
  const summary = run(tool('compare_project'), [fixture, dir, '--require-exact-bytecode'], undefined, status);
  writeFileSync(join(dir, '..', 'instruction-summary.json'), summary);
  return JSON.parse(summary);
}
const rebuilt = compare(build('rebuilt', source), 0);
assert.equal(rebuilt.rawBytecodeIdenticalModules, 1);
assert.equal(rebuilt.normalizedFunctionBodiesIdentical, verification.functionCount);
assert.equal(rebuilt.semanticEquivalenceProven, false);

const changed = source.replace('vector<T0>[]', 'vector<u8>[]');
assert.notEqual(changed, source);
assert.equal(compare(build('changed-type', changed), 1).unverifiedBodies, 1);
const extra = compare(build('extra-module', source, true), 1);
assert.equal(extra.exactModuleBytecodeMatch, false);
assert.equal(extra.moduleSetsMatch, false);
assert.equal(extra.unexpectedRebuiltModules.length, 1);
assert.match(extra.unexpectedRebuiltModules[0], /::extra$/);
console.log('Generic constructors and nested calls rebuilt byte-for-byte. Altered type and extra module rejected.');
