#!/usr/bin/env node
// Generates deterministic Quint MBT ITF traces from docs/models/sync_model.qnt
// for real-code conformance replay in extension/tests/sync-model.conformance.test.ts.

import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const SPEC = resolve(ROOT, 'docs/models/sync_model.qnt');
const OUT_DIR = resolve(process.argv[2] ?? resolve(ROOT, 'docs/models/traces'));

const SEEDS = Array.from({ length: 24 }, (_, i) => 100 + i);
const MAX_STEPS = 50;

rmSync(OUT_DIR, { recursive: true, force: true });
mkdirSync(OUT_DIR, { recursive: true });

const actionsSeen = new Set();

function runQuint(args, outFile, allowViolation = false) {
  try {
    execFileSync('npx', ['--no-install', '@informalsystems/quint', 'run', ...args, `--out-itf=${outFile}`, SPEC], {
      cwd: ROOT,
      stdio: 'pipe',
    });
  } catch (err) {
    if (!allowViolation) throw err;
  }
  const itf = JSON.parse(readFileSync(outFile, 'utf8'));
  delete itf['#meta'].description;
  delete itf['#meta'].timestamp;
  for (const s of itf.states) {
    if (s['mbt::actionTaken']) actionsSeen.add(s['mbt::actionTaken']);
  }
  writeFileSync(outFile, JSON.stringify(itf));
}

for (const seed of SEEDS) {
  runQuint(
    ['--main=sync_model', '--mbt', `--seed=${seed}`, `--max-steps=${MAX_STEPS}`, '--max-samples=1'],
    resolve(OUT_DIR, `seed-${seed}.itf.json`),
  );
}

// Targeted witness traces guaranteeing rare actions (tombstone purge and lost upload response).
runQuint(
  [
    '--main=sync_model',
    '--mbt',
    '--seed=7',
    '--max-steps=60',
    '--max-samples=2000',
    '--invariant=budget.purges > 0',
  ],
  resolve(OUT_DIR, 'witness-purge.itf.json'),
  true,
);

runQuint(
  [
    '--main=sync_model',
    '--mbt',
    '--seed=11',
    '--max-steps=60',
    '--max-samples=2000',
    '--invariant=not(server.epoch == 1 and server.recs.get(0).present and server.recs.get(0).v != 0 and devices.get(0).mirror.get(0) == 0 and devices.get(1).mirror.get(0) == 0)',
  ],
  resolve(OUT_DIR, 'witness-lost-response.itf.json'),
  true,
);

console.log(`Generated ${SEEDS.length + 2} ITF traces in ${OUT_DIR}`);
console.log(`Actions covered (${actionsSeen.size}): ${[...actionsSeen].sort().join(', ')}`);
