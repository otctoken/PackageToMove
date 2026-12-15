/** Require an exact generic constructor round-trip. Separately exercise
 * control flow with values that cannot be copied or dropped. */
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

function decompile(original: string, name: string, fixture: string) {
  const bytes = readFileSync(join(original, 'TypeProbe/bytecode_modules', name + '.mv')).toString('base64');
  const input = JSON.stringify({ data: { object: { package: { modules: { nodes: [{ name, bytes }] } } } } });
  writeFileSync(fixture, input);
  const result = run(tool('verify_package'), [], input).split(/\r?\n/).find(s => s.startsWith('RESULT '));
  assert(result);
  return JSON.parse(result.slice(7));
}
const original = build('original', readFileSync('tests/fixtures/generic-constructors.move', 'utf8'));
const fixture = join(out, 'original.json');
const { source, verification } = decompile(original, 'generics', fixture);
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

// Keep the test harness out of the decompiler input. Exercise the same
// non-copyable, non-droppable values against both compiled implementations.
const linearInput = join(out, 'linear.json');
const linearSource = readFileSync('tests/fixtures/linear-loop.move', 'utf8');
const linear = build('linear', linearSource);
const recovered = decompile(linear, 'linear_loop', linearInput);
const roundtrip = build('linear-rebuilt', recovered.source);
const summary = JSON.parse(run(tool('compare_project'), [linearInput, roundtrip]));
assert.equal(summary.functions, 1);
assert.equal(summary.unverifiedBodies, 0);
// A wrong destination still compiles and has the same push count.
const misrouted = linearSource.replace('deferred.push_back(order)', 'cancelled.push_back(order)');
assert.notEqual(misrouted, linearSource);
const rejected = run(tool('compare_project'), [linearInput, build('misrouted', misrouted)], undefined, 1);
assert.equal(JSON.parse(rejected).unverifiedBodies, 1);
for (const dir of [linear, roundtrip]) {
  const root = resolve(dir, '..');
  mkdirSync(join(root, 'tests'), { recursive: true });
  writeFileSync(join(root, 'tests/linear.move'), readFileSync('tests/fixtures/linear-loop-tests.move'));
  const log = run('sui', ['move', 'test', '--path', root, '--silence-warnings']);
  assert.match(log, /Total tests: 2; passed: 2; failed: 0/, log);
}
console.log('Original and rebuilt linear loops passed all 16 flag combinations and empty input.');
