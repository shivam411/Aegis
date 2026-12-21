// Static sites, signed-in devices and per-user sign-in rules.
const { test, expect, login } = require('./fixtures');

test.describe.configure({ mode: 'serial' });

test('a static site is uploaded, deployed and served', async ({ page }) => {
  await login(page);
  await page.locator('[data-action="new-site"]').click();
  await expect(page.getByRole('heading', { name: 'New static site' })).toBeVisible();
  await page.locator('#site-name').fill('ui-landing');
  await page.locator('#site-file').setInputFiles({
    name: 'index.html',
    mimeType: 'text/html',
    buffer: Buffer.from('<!doctype html><title>Hello</title><h1>Hello from a static site</h1>'),
  });
  await page.locator('[data-action="create-site"]').click();
  await expect(page.getByRole('heading', { name: 'ui-landing' })).toBeVisible();
  // The deploy tab offers an upload, not a repository form.
  await expect(page.locator('[data-card="site-upload"]')).toBeVisible();
  await expect(page.locator('[data-action="deploy"]')).toHaveCount(0);
  await expect(page.locator('body')).toContainText('Running', { timeout: 120000 });

  // A new version.
  await page.locator('#site-new-version').setInputFiles({
    name: 'site.html',
    mimeType: 'text/html',
    buffer: Buffer.from('<!doctype html><h1>Version two</h1>'),
  });
  await page.locator('[data-action="upload-site"]').click();
  await expect(page.locator('.toast', { hasText: 'Uploaded' })).toBeVisible();

  // Something that is not a site is refused with a reason.
  await page.locator('#site-new-version').setInputFiles({ name: 'tool.exe', mimeType: 'application/octet-stream', buffer: Buffer.from('MZ') });
  await page.locator('[data-action="upload-site"]').click();
  await expect(page.locator('.toast', { hasText: /Upload an \.html file/ })).toBeVisible();
});

test('signed-in devices lists this browser', async ({ page }) => {
  await login(page);
  await page.goto('/#/account');
  const card = page.locator('[data-card="devices"]');
  await expect(card).toBeVisible();
  await expect(card.locator('tr[data-device]').first()).toContainText('This device');
  await expect(card.locator('[data-action="end-others"]')).toBeVisible();
});

test('sign-in rules refuse a list that locks you out, and save a limit', async ({ page }) => {
  await login(page);
  await page.goto('/#/account');
  const row = page.locator('tr[data-user="admin"]');
  await row.locator('[data-action="user-rules"]').click();
  await page.locator('#allowed-ips').fill('10.9.8.7');
  await page.locator('dialog [data-confirm]').click();
  await expect(page.locator('.toast', { hasText: /locked out/ })).toBeVisible();

  await row.locator('[data-action="user-rules"]').click();
  await expect(page.locator('#allowed-ips')).toHaveValue('');
  await page.locator('#limit-on').check();
  await page.locator('#max-ips').fill('2');
  await page.locator('dialog [data-confirm]').click();
  await expect(page.locator('.toast', { hasText: 'sign-in rules saved' })).toBeVisible();

  // Put it back.
  await row.locator('[data-action="user-rules"]').click();
  await expect(page.locator('#max-ips')).toHaveValue('2');
  await page.locator('#limit-on').uncheck();
  await page.locator('dialog [data-confirm]').click();
  await expect(page.locator('.toast', { hasText: 'sign-in rules saved' }).last()).toBeVisible();
});
