// The Phase 0 scenario, done entirely in the browser: create an app from a
// git repository, deploy it, watch the pipeline, read logs, stop/start/
// restart, redeploy, roll back, and audit what happened.
const { test, expect, env, login, confirm, appBody, commit } = require('./fixtures');
const fs = require('fs');

const APP_PORT = Number(process.env.AEGIS_E2E_APP_PORT || 18650);

test.describe.configure({ mode: 'serial' });

test('the eye button shows and hides the password', async ({ page }) => {
  await page.goto('/');
  const input = page.locator('#password');
  await input.fill('secret-value');
  await expect(input).toHaveAttribute('type', 'password');
  await page.getByRole('button', { name: 'Show password' }).click();
  await expect(input).toHaveAttribute('type', 'text');
  await page.getByRole('button', { name: 'Mask password' }).click();
  await expect(input).toHaveAttribute('type', 'password');
});

test('sign-in is required and wrong passwords are rejected', async ({ page }) => {
  await page.goto('/');
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  await page.getByLabel('Password', { exact: true }).fill('not-the-password');
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('alert')).toContainText(/invalid|incorrect|wrong/i);
  await expect(page.getByRole('heading', { name: 'Overview' })).toHaveCount(0);

  // The API itself refuses the browser without a session.
  const res = await page.request.get('/api/v1/projects');
  expect(res.status()).toBe(401);
});

test('overview shows host resources and an empty state', async ({ page }) => {
  await login(page);
  for (const tile of ['cpu', 'memory', 'disk', 'load']) {
    await expect(page.locator(`[data-tile="${tile}"] .value`)).not.toBeEmpty();
  }
  await expect(page.locator('[data-tile="memory"] [role="meter"]')).toHaveAttribute('aria-valuenow', /\d+/);
  await expect(page.getByText('No apps yet')).toBeVisible();
  await expect(page.locator('#conn')).toHaveText('Live');
});

test('full lifecycle from the browser', async ({ page }) => {
  const { repo } = env();
  await login(page);

  await test.step('new app wizard detects and saves settings', async () => {
    await page.getByRole('link', { name: '+ New app' }).click();
    await page.getByLabel('Repository URL').fill(repo);
    await page.getByLabel('Branch').fill('main');
    await page.getByLabel('App name', { exact: true }).fill('shop');
    await page.getByRole('button', { name: 'Detect settings →' }).click();
    await expect(page.getByText('Detected: Node.js')).toBeVisible();
    await expect(page.getByLabel('Start command')).toHaveValue('npm start');
    await expect(page.getByLabel('Health check URL')).toHaveValue('http://127.0.0.1:3000/health');
    // Changing the port moves the health check with it.
    await page.getByLabel('Port').fill(String(APP_PORT));
    await expect(page.getByLabel('Health check URL')).toHaveValue(`http://127.0.0.1:${APP_PORT}/health`);
    await page.getByLabel('Test command').fill('node -e "process.exit(0)"');
    await page.getByRole('button', { name: 'Create app' }).click();
    await expect(page).toHaveURL(/#\/apps\/shop$/);
  });

  await test.step('the first deployment runs through all seven stages', async () => {
    const pipeline = page.locator('[data-deployment]');
    for (const stage of ['Clone', 'Install', 'Build', 'Test', 'Package', 'Verify', 'Promote']) {
      await expect(pipeline.locator(`[data-stage="${stage}"]`)).toHaveAttribute('data-state', /success|skipped/, { timeout: 90_000 });
    }
    await expect(pipeline.locator('[data-status="Success"]')).toBeVisible();
    await expect(pipeline.getByText('is live')).toBeVisible();
    await expect(page.locator('.page-header [data-status="Running"]')).toBeVisible();
    expect((await appBody(APP_PORT)).version).toBe('v1');
    // The dashboard's settings reached the build.
    await pipeline.getByText('Build log').click();
    await expect(pipeline.locator('[data-build-log]')).toContainText('Applied project settings');
  });

  await test.step('overview card', async () => {
    await page.getByRole('link', { name: 'Overview' }).click();
    const card = page.locator('[data-app="shop"]');
    await expect(card.locator('[data-status="Running"]')).toBeVisible();
    await expect(card.locator('.facts')).toContainText('Restarts0');
    await card.getByRole('link', { name: 'shop' }).click();
  });

  await test.step('live logs: search, pause, download', async () => {
    await page.getByRole('link', { name: 'Logs' }).click();
    const log = page.locator('[data-log]');
    await expect(page.locator('[data-log-status]')).toHaveText('Live');
    await expect(log).toContainText(`running on port ${APP_PORT}`);
    await page.getByLabel('Search logs').fill('running on port');
    await expect(log.locator('mark').first()).toHaveText('running on port');
    await page.getByLabel('Search logs').fill('no-such-line');
    await expect(log).toContainText('No lines match');
    await page.getByLabel('Search logs').fill('');
    await page.getByRole('button', { name: 'Pause' }).click();
    await expect(page.getByRole('button', { name: 'Resume' })).toBeVisible();
    await page.getByRole('button', { name: 'Resume' }).click();
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: 'Download' }).click(),
    ]);
    expect(download.suggestedFilename()).toMatch(/^shop-.*\.log$/);
    const text = fs.readFileSync(await download.path(), 'utf8');
    expect(text).toContain(`running on port ${APP_PORT}`);
  });

  await test.step('restart, stop and start with confirmations', async () => {
    const header = page.locator('.page-header');
    await header.getByRole('button', { name: 'Restart' }).click();
    await confirm(page, 'Restart');
    await expect(header).toContainText('1 restart');
    await expect(header.locator('[data-status="Running"]')).toBeVisible();

    // Cancelling does nothing.
    await header.getByRole('button', { name: 'Stop' }).click();
    await confirm(page, 'Cancel');
    await expect(header.locator('[data-status="Running"]')).toBeVisible();

    await header.getByRole('button', { name: 'Stop' }).click();
    await confirm(page, 'Stop');
    await expect(header.locator('[data-status="Stopped"]')).toBeVisible();
    await expect.poll(() => appBody(APP_PORT)).toBeNull();

    await header.getByRole('button', { name: 'Start' }).click();
    await expect(header.locator('[data-status="Running"]')).toBeVisible();
    await expect.poll(async () => (await appBody(APP_PORT))?.version).toBe('v1');
  });

  await test.step('redeploy a new commit', async () => {
    commit(repo, 'v2');
    await page.getByRole('link', { name: 'Deploy', exact: true }).click();
    // Rolling and Blue-green are offered, with what they need.
    await page.getByLabel('Strategy').selectOption('Rolling');
    await expect(page.locator('[data-strategy-hint]')).toContainText('built-in proxy');
    await page.getByLabel('Strategy').selectOption('GracefulSwitch');
    await page.locator('form').getByRole('button', { name: 'Deploy' }).click();
    const pipeline = page.locator('[data-deployment]');
    await expect(pipeline.locator('[data-status="Success"]')).toBeVisible({ timeout: 90_000 });
    await expect.poll(async () => (await appBody(APP_PORT))?.version).toBe('v2');
  });

  await test.step('roll back from the release history', async () => {
    await page.getByRole('link', { name: 'Releases' }).click();
    const rows = page.locator('[data-release]');
    await expect(rows).toHaveCount(2);
    await expect(rows.first().locator('[data-status="Live"]')).toBeVisible();
    await rows.nth(1).getByRole('button', { name: 'Roll back' }).click();
    await confirm(page, 'Roll back');
    await expect(rows.nth(1).locator('[data-status="Live"]')).toBeVisible();
    await expect.poll(async () => (await appBody(APP_PORT))?.version).toBe('v1');
  });

  await test.step('settings are saved as dashboard overrides', async () => {
    await page.getByRole('link', { name: 'Settings' }).click();
    await expect(page.getByLabel('Port')).toHaveValue(String(APP_PORT));
    await page.getByLabel('Build command').fill('echo dashboard build');
    await page.getByRole('button', { name: 'Add variable' }).click();
    await page.getByLabel('Variable 1 name').fill('GREETING');
    await page.getByLabel('Variable 1 value').fill('hello');
    await page.getByRole('button', { name: 'Save settings' }).click();
    // The aegis.toml diff is shown before saving.
    const diff = page.locator('dialog[open] pre.diff');
    await expect(diff.locator('.add', { hasText: 'build_command = "echo dashboard build"' })).toBeVisible();
    await expect(diff.locator('.add', { hasText: 'GREETING = "hello"' })).toBeVisible();
    await confirm(page, 'Save settings');
    await expect(page.locator('.toast', { hasText: 'Settings saved' })).toBeVisible();
    // The server validates what the browser can't.
    await page.getByLabel('Health check URL').fill('ftp://example.com/');
    await page.getByRole('button', { name: 'Save settings' }).click();
    await expect(page.locator('.toast.bad', { hasText: 'health check URL' })).toBeVisible();
    await page.reload();
    await expect(page.getByLabel('Build command')).toHaveValue('echo dashboard build');
    await expect(page.getByLabel('Variable 1 value')).toHaveValue('hello');
    await page.getByRole('button', { name: 'View aegis.toml' }).click();
    await expect(page.locator('dialog[open] pre.diff')).toContainText('GREETING = "hello"');
    await confirm(page, 'Close');

    // Secrets are write-only; saving one offers a restart.
    await page.getByLabel('Name', { exact: true }).fill('API_KEY');
    // The value is a textarea, so multi-line values (PEM keys) keep their
    // line breaks; it is masked until "Show" is pressed.
    const secretValue = page.getByLabel('Value', { exact: true });
    await secretValue.fill('s3cret-value\nsecond-line');
    await expect(secretValue).toHaveValue('s3cret-value\nsecond-line');
    const showSecret = page.locator('[data-action="toggle-secret"]');
    if (await showSecret.isVisible()) {
      await expect(secretValue).toHaveClass(/masked/);
      await showSecret.click();
      await expect(showSecret).toHaveAttribute('aria-pressed', 'true');
      await expect(secretValue).not.toHaveClass(/masked/);
    }
    await page.getByRole('button', { name: 'Save secret' }).click();
    await confirm(page, 'Restart');
    await expect(page.locator('.toast', { hasText: 'Restarted' })).toBeVisible();
    await expect(page.locator('td', { hasText: 'API_KEY' })).toBeVisible();
    await expect(page.locator('body')).not.toContainText('s3cret-value');
    await expect(secretValue).toHaveValue('');

    await page.getByRole('button', { name: 'Generate secret' }).click();
    await confirm(page, 'Generate');
    await expect(page.locator('[data-secret]').nth(1)).toHaveText(/\S{20,}/);
    await page.getByRole('button', { name: 'Send test delivery' }).click();
    await expect(page.locator('.toast', { hasText: 'Test delivery accepted' })).toBeVisible();
    await expect(page.locator('ul.deliveries li').first()).toContainText('pong');
  });

  await test.step('domains are added and removed', async () => {
    const card = page.locator('#domains');
    // The test daemon runs without [proxy], so the card says so.
    await expect(card.locator('.alert.warn')).toContainText('proxy is off');
    await card.locator('#domain-name').fill('Shop.Example.com');
    await card.locator('#domain-tls').selectOption('off');
    await card.getByRole('button', { name: 'Add domain' }).click();
    const row = card.locator('tr[data-domain="shop.example.com"]');
    await expect(row).toBeVisible();
    await expect(row).toContainText('HTTP only');
    // Invalid names are refused by the server.
    await card.locator('#domain-name').fill('a.*.example.com');
    await card.getByRole('button', { name: 'Add domain' }).click();
    await expect(page.locator('.toast.bad', { hasText: 'wildcard' })).toBeVisible();
    // A wildcard as the first label covers every subdomain.
    await card.locator('#domain-name').fill('*.example.com');
    await card.locator('#domain-tls').selectOption('off');
    await card.getByRole('button', { name: 'Add domain' }).click();
    const wildcard = card.locator('tr[data-domain="*.example.com"]');
    await expect(wildcard).toContainText('HTTP only');
    await wildcard.getByRole('button', { name: 'Remove' }).click();
    await confirm(page, 'Remove');
    await expect(wildcard).toHaveCount(0);
    await row.getByRole('button', { name: 'Remove' }).click();
    await confirm(page, 'Remove');
    await expect(row).toHaveCount(0);
    await expect(card).toContainText('No domains yet.');
  });

  await test.step('deployments timeline and stage detail', async () => {
    await page.getByRole('link', { name: 'Deployments' }).click();
    const rows = page.locator('tr[data-deployment]');
    await expect(rows).toHaveCount(2);
    await expect(rows.first()).toContainText('shop');
    await page.getByLabel('Status').selectOption('Failed');
    await expect(page.getByText('No deployments match.')).toBeVisible();
    await page.getByLabel('Status').selectOption('');
    await rows.last().click();
    await expect(page).toHaveURL(/#\/deployments\/.+/);
    await expect(page.locator('[data-stage="Promote"]')).toHaveAttribute('data-state', 'success');
    const events = page.locator('[data-events] li');
    await expect(events.first()).toHaveAttribute('data-event-type', 'DeploymentQueued');
    await expect(page.locator('[data-events]')).toContainText('BuildStageTest');
  });

  await test.step('audit log with filters', async () => {
    await page.getByRole('link', { name: 'Events' }).click();
    await page.getByLabel('Category').selectOption('process');
    const list = page.locator('[data-events]');
    await expect(list.locator('[data-event-type="ProcessStopRequested"]')).toContainText('by user:admin');
    await expect(list.locator('[data-event-type="UserLoggedIn"]')).toHaveCount(0);
    await page.getByLabel('Category').selectOption('access');
    await expect(list.locator('[data-event-type="UserLoginFailed"]').first()).toBeVisible();
    await page.getByLabel('Category').selectOption('all');
    await page.getByLabel('Filter events').fill('RollbackCompleted');
    await expect(list.locator('li')).toHaveCount(1);
  });
});

test('API tokens, theme, shortcuts and sign-out', async ({ page }) => {
  await login(page);
  await page.getByRole('link', { name: 'Account' }).click();
  await page.getByLabel('Name', { exact: true }).fill('ci');
  await page.getByLabel('Scope').selectOption('read');
  await page.getByRole('button', { name: 'Create token' }).click();
  const token = await page.locator('[data-secret]').textContent();
  expect(token).toMatch(/^aegis_/);
  // The new token works against the API.
  const res = await page.request.get('/api/v1/projects', { headers: { Authorization: `Bearer ${token}` } });
  expect(res.status()).toBe(200);

  await page.locator('[data-token="ci"]').getByRole('button', { name: 'Revoke' }).click();
  await confirm(page, 'Revoke');
  await expect(page.locator('[data-token="ci"]')).toHaveCount(0);
  const revoked = await page.request.get('/api/v1/projects', { headers: { Authorization: `Bearer ${token}` } });
  expect(revoked.status()).toBe(401);

  await page.getByLabel('Theme', { exact: true }).selectOption('dark');
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
  await page.keyboard.press('t');
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');

  await page.keyboard.press('g');
  await page.keyboard.press('d');
  await expect(page).toHaveURL(/#\/deployments$/);
  await page.keyboard.press('?');
  await expect(page.locator('dialog[open]')).toContainText('Keyboard shortcuts');
  await page.keyboard.press('Escape');
  await expect(page.locator('dialog[open]')).toHaveCount(0);

  await page.locator('#signout').click();
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  const after = await page.request.get('/api/v1/projects');
  expect(after.status()).toBe(401);
});
