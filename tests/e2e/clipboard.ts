import { BrowserContext } from '@playwright/test';

// Each engine knows a different subset of the clipboard permissions, and
// granting one it does not know throws. Firefox needs none: Playwright's build
// lets pages read the clipboard as is.
const PERMISSIONS: Record<string, string[]> = {
  chromium: ['clipboard-read', 'clipboard-write'],
  webkit: ['clipboard-read'],
  firefox: [],
};

export async function grantClipboard(context: BrowserContext): Promise<void> {
  await context.grantPermissions(PERMISSIONS[context.browser()!.browserType().name()]);
}
