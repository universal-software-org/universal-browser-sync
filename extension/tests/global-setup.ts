// Starts the real server once for the whole vitest run; tests read its URL via inject('serverUrl').
import type { TestProject } from 'vitest/node';

import { type DevServer, startDevServer } from './dev-server';

declare module 'vitest' {
  export interface ProvidedContext {
    serverUrl: string;
    adminUrl: string;
  }
}

let server: DevServer | undefined;

export async function setup(project: TestProject): Promise<void> {
  server = await startDevServer();
  project.provide('serverUrl', server.url);
  project.provide('adminUrl', server.adminUrl);
}

export async function teardown(): Promise<void> {
  await server?.stop();
}
