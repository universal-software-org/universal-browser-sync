// Builds and starts the real server (embedded Postgres, throwaway database)
// once for the whole test run. Tests read its URL via inject('serverUrl').
import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import path from 'node:path';
import type { TestProject } from 'vitest/node';

declare module 'vitest' {
  export interface ProvidedContext {
    serverUrl: string;
  }
}

const repoRoot = path.resolve(import.meta.dirname, '../..');
let server: ChildProcess | undefined;

export async function setup(project: TestProject): Promise<void> {
  execFileSync('cargo', ['build', '--release', '-q', '-p', 'ubs-server', '--example', 'dev_server'], {
    cwd: repoRoot,
    stdio: 'inherit',
  });
  server = spawn(path.join(repoRoot, 'target/release/examples/dev_server'), {
    env: { ...process.env, UBS_DEV_PORT: '0', UBS_DEV_EPHEMERAL: '1', RUST_LOG: 'warn' },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  const url = await new Promise<string>((resolve, reject) => {
    let out = '';
    server!.stdout!.on('data', (chunk: Buffer) => {
      out += chunk.toString();
      const match = /UBS_DEV_SERVER_READY (\S+)/.exec(out);
      if (match?.[1]) resolve(match[1]);
    });
    server!.on('exit', (code) => reject(new Error(`dev server exited early with code ${code}`)));
    timer = setTimeout(() => reject(new Error('dev server did not start within 120s')), 120_000);
  }).finally(() => clearTimeout(timer));
  project.provide('serverUrl', url);
}

export async function teardown(): Promise<void> {
  if (!server || server.exitCode !== null) return;
  const exited = new Promise((resolve) => server!.once('exit', resolve));
  server.kill('SIGTERM');
  await exited;
}
