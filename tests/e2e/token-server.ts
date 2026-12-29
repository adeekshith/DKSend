import { spawn } from 'child_process';
import { mkdtempSync } from 'fs';
import { join } from 'path';
import { tmpdir } from 'os';

export const TOKEN = 'e2e-upload-token';

export interface TokenServer {
  base: string;
  stop: () => void;
}

// The shared webServer runs without UPLOAD_TOKEN, so suites that need one
// spawn their own instance, on a port per worker so that projects running side
// by side do not share it.
export async function startTokenServer(parallelIndex: number): Promise<TokenServer> {
  const port = 3100 + parallelIndex;
  const base = `http://127.0.0.1:${port}`;
  const repoRoot = join(__dirname, '../..');
  const bin = process.env.SERVER_BIN || join(repoRoot, 'target/debug/dksend');
  const server = spawn(bin, [], {
    env: {
      ...process.env,
      PORT: String(port),
      UPLOAD_TOKEN: TOKEN,
      DATA_DIR: mkdtempSync(join(tmpdir(), 'dksend-auth-e2e-')),
      ACCESS_LOG: '0',
    },
    // The server loads static/ relative to its working directory
    cwd: repoRoot,
    stdio: 'ignore',
  });
  for (let i = 0; i < 50; i++) {
    try {
      const response = await fetch(`${base}/healthz`);
      if (response.ok) return { base, stop: () => server.kill('SIGTERM') };
    } catch (_) {
      // not up yet
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  server.kill('SIGTERM');
  throw new Error('token-protected server did not become ready');
}
