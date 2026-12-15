// Builds and starts the real server (throwaway SQLite database).
// Shared by the vitest and Playwright global setups.
import { type ChildProcess, execFileSync, spawn } from 'node:child_process';
import path from 'node:path';

export const repoRoot = path.resolve(import.meta.dirname, '../..');

/** The dev server's admin API token (`DEV_ADMIN_TOKEN` in dev_server.rs). */
export const DEV_ADMIN_TOKEN = 'dev-only-admin-token-dev-only-admin-token';

export interface DevServer {
  url: string;
  /** The admin API, which moves accounts between cells. */
  adminUrl: string;
  stop(): Promise<void>;
}

export async function startDevServer(extraEnv: Record<string, string> = {}): Promise<DevServer> {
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
    env: {
      ...process.env,
      UBS_DEV_PORT: '0',
      UBS_DEV_EPHEMERAL: '1',
      UBS_DEV_CELL: 'c7',
      UBS_DEV_ADMIN_PORT: '0',
      RUST_LOG: 'warn',
      ...extraEnv,
    },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  let out = '';
  const url = await new Promise<string>((resolve, reject) => {
    server.stdout!.on('data', (chunk: Buffer) => {
      out += chunk.toString();
      const match = /UBS_DEV_SERVER_READY (\S+)/.exec(out);
      if (match?.[1]) resolve(match[1]);
    });
    server.on('exit', (code) => reject(new Error(`dev server exited early with code ${code}`)));
    timer = setTimeout(() => reject(new Error('dev server did not start within 120s')), 120_000);
  }).finally(() => clearTimeout(timer));

  // Printed before the server is ready.
  const adminUrl = /UBS_DEV_ADMIN_URL (\S+)/.exec(out)?.[1] ?? '';

  return {
    url,
    adminUrl,
    async stop() {
      if (server.exitCode !== null) return;
      const exited = new Promise((resolve) => server.once('exit', resolve));
      server.kill('SIGTERM');
      await exited;
    },
  };
}
