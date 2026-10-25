// Starts the real server for the Playwright run and exposes its URL to tests.
import { startDevServer } from '../tests/dev-server';

export default async function globalSetup(): Promise<() => Promise<void>> {
  const server = await startDevServer();
  process.env.UBS_E2E_SERVER = server.url;
  process.env.UBS_E2E_ADMIN = server.adminUrl;
  return () => server.stop();
}
