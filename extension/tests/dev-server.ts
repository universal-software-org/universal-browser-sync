// Builds and starts the real server (throwaway SQLite database).
// Shared by the vitest and Playwright global setups.
import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import path from 'node:path';

export const repoRoot = path.resolve(import.meta.dirname, '../..');

export interface DevServer {
  url: string;
  stop(): Promise<void>;
}

export async function startDevServer(): Promise<DevServer> {
  execFileSync(
    'cargo',
    ['build', '--release', '-q', '-p', 'ubs-server', '--example', 'dev_server', '-p', 'ubs-cli', '--bin', 'ubs'],
    {
      cwd: repoRoot,
      stdio: 'inherit',
    },
  );
  const server: ChildProcess = spawn(path.join(repoRoot, 'target/release/examples/dev_server'), {
    // Not the default c1, so nothing passes by assuming it.
    env: { ...process.env, UBS_DEV_PORT: '0', UBS_DEV_EPHEMERAL: '1', UBS_DEV_CELL: 'c7', RUST_LOG: 'warn' },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  const url = await new Promise<string>((resolve, reject) => {
    let out = '';
    server.stdout!.on('data', (chunk: Buffer) => {
      out += chunk.toString();
      const match = /UBS_DEV_SERVER_READY (\S+)/.exec(out);
      if (match?.[1]) resolve(match[1]);
    });
    server.on('exit', (code) => reject(new Error(`dev server exited early with code ${code}`)));
    timer = setTimeout(() => reject(new Error('dev server did not start within 120s')), 120_000);
  }).finally(() => clearTimeout(timer));

  return {
    url,
    async stop() {
      if (server.exitCode !== null) return;
      const exited = new Promise((resolve) => server.once('exit', resolve));
      server.kill('SIGTERM');
      await exited;
    },
  };
}
