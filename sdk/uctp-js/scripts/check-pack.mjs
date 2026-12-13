// Packaging gate: `npm pack --dry-run` must ship exactly the public surface.
// Run with `npm run pack:check`; CI runs it on every change to this package.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';

const root = new URL('..', import.meta.url);
const manifest = JSON.parse(readFileSync(new URL('package.json', root), 'utf8'));
const [report] = JSON.parse(execFileSync('npm', ['pack', '--dry-run', '--json', '--ignore-scripts'], {
  cwd: root, encoding: 'utf8',
}));
const shipped = report.files.map(file => file.path).sort();
assert.deepEqual(shipped, ['LICENSE', 'README.md', 'client.mjs', 'index.d.ts', 'package.json']);
assert.equal(report.name, manifest.name);
assert.equal(report.version, manifest.version);
// Every export target must be inside the tarball.
for (const target of Object.values(manifest.exports['.'])) {
  assert.ok(shipped.includes(target.replace(/^\.\//, '')), `export ${target} not packed`);
}
// Publishing stays disabled until the npm organisation and token exist.
assert.equal(manifest.private, true);
console.log(`${report.filename}: ${shipped.length} files, ${report.size} bytes packed`);
