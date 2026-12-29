// System page (updates, storage) and the Docker page with its separate permission.
const { test, expect, login } = require('./fixtures');

test.describe.configure({ mode: 'serial' });

test('system page shows updates and storage, and cleanup settings save', async ({ page }) => {
  await login(page);
  await page.getByRole('link', { name: 'System' }).click();
  await expect(page.getByRole('heading', { name: 'System' })).toBeVisible();
  await expect(page.locator('[data-card="updates"]')).toContainText('Running');
  await expect(page.locator('[data-card="storage"] [data-storage-total]')).toBeVisible();
  await expect(page.locator('[data-card="storage"] [data-cat="old_builds"]')).toBeVisible();

  // Dates read "05 December 2026 14:30".
  await page.goto('/#/events');
  await expect(page.locator('[data-events] li time').first()).toHaveText(/^\d{2} [A-Z][a-z]+ \d{4} \d{2}:\d{2}$/);
  await page.goto('/#/system');
  await expect(page.locator('[data-card="storage"] [data-storage-total]')).toBeVisible();

  await page.locator('#log-days').fill('9');
  await page.locator('#auto-clean').check();
  await page.locator('[data-action="save-auto"]').click();
  await expect(page.locator('.toast', { hasText: 'Saved' })).toBeVisible();
  await expect(page.locator('#log-days')).toHaveValue('9');
  await expect(page.locator('#auto-clean')).toBeChecked();
  // Put it back.
  await page.locator('#auto-clean').uncheck();
  await page.locator('[data-action="save-auto"]').click();
  await expect(page.locator('#auto-clean')).not.toBeChecked();
});

test('docker is for the owner; others only when allowed', async ({ page }) => {
  await login(page);
  await expect(page.getByRole('link', { name: 'Docker' })).toBeVisible();
  await page.getByRole('link', { name: 'Docker' }).click();
  await expect(page.getByRole('heading', { name: 'Docker' })).toBeVisible();
  // This machine may or may not run Docker: either answer is a proper page.
  await expect(page.locator('[data-card="containers"]')).toContainText(/Containers/);

  await page.goto('/#/account');
  const row = page.locator('tr[data-user="admin"]');
  await expect(row.locator('[data-docker-access="admin"]')).toBeChecked();
  await expect(row.locator('[data-docker-access="admin"]')).toBeDisabled();
});

test('log filters: level chips and regex search', async ({ page }) => {
  await login(page);
  const card = page.locator('[data-app]').first();
  const name = await card.getAttribute('data-app');
  await page.goto(`/#/apps/${name}/logs`);
  await expect(page.locator('[data-log-count]')).toContainText('lines');
  await page.locator('[data-level="debug"]').click();
  await expect(page.locator('[data-level="debug"]')).toHaveAttribute('aria-pressed', 'false');
  await page.locator('#log-regex').check();
  await page.getByLabel('Search logs').fill('(');
  await expect(page.getByLabel('Search logs')).toHaveAttribute('aria-invalid', 'true');
  await page.getByLabel('Search logs').fill('run+ning');
  await expect(page.getByLabel('Search logs')).not.toHaveAttribute('aria-invalid', 'true');
  await page.locator('[data-log-range]').selectOption('custom');
  await expect(page.locator('[data-log-from]')).toBeVisible();
  await page.locator('[data-log-range]').selectOption('3600');
  await expect(page.locator('[data-log-from]')).toBeHidden();
});

test('delete server lists what is lost and needs the phrase typed', async ({ page }) => {
  await login(page);
  await page.goto('/#/system');
  const card = page.locator('[data-card="delete-server"]');
  await expect(card).toBeVisible();
  await card.locator('[data-action="delete-server"]').click();
  const dlg = page.locator('dialog[open]');
  await expect(dlg.locator('[data-delete-warnings]')).toContainText(/\d+ apps? with their releases/);
  const confirmBtn = dlg.getByRole('button', { name: 'Delete everything' });
  await expect(confirmBtn).toBeDisabled();
  await dlg.getByLabel('Type delete server to confirm').fill('delete');
  await expect(confirmBtn).toBeDisabled();
  await dlg.getByLabel('Type delete server to confirm').fill('delete server');
  await expect(confirmBtn).toBeEnabled();
  // Not confirmed here: the later specs need the apps.
  await dlg.getByRole('button', { name: 'Cancel' }).click();
  await expect(page.locator('dialog[open]')).toHaveCount(0);
});

test('servers page lists this server and refuses an address nobody answers', async ({ page }) => {
  await login(page);
  await page.getByRole('link', { name: 'Servers' }).click();
  await expect(page.getByRole('heading', { name: 'Servers', exact: true })).toBeVisible();
  const row = page.locator('tr[data-server]').first();
  await expect(row).toContainText('this server');
  await expect(row).toContainText('online');
  // With only this server there is nothing to switch between.
  await expect(page.locator('#server-switch')).toBeHidden();

  await page.locator('#server-name').fill('ghost');
  await page.locator('#server-url').fill('http://127.0.0.1:9');
  await page.locator('#server-key').fill('aegis_not-a-real-key');
  await page.locator('[data-action="add-server"]').click();
  await expect(page.locator('.toast', { hasText: /Can't reach the server|didn't answer/ })).toBeVisible();
  await expect(page.locator('tr[data-server]')).toHaveCount(1);
});

test('the sidebar shows the whole menu on a wide screen', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 720 });
  await login(page);
  const nav = page.getByRole('navigation', { name: 'Main' });
  // A link that is only cut off by its container still counts as "visible",
  // so check that the last ones are really in view.
  await expect(nav.getByRole('link', { name: 'Account' })).toBeInViewport({ ratio: 1 });
  await expect(nav.getByRole('link', { name: 'Docs' })).toBeInViewport({ ratio: 1 });
});
