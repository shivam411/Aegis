// Hidden apps and per-user app lists. Runs after the other specs and uses
// whichever app they left behind; everything is restored at the end.
const { test, expect, login, confirm } = require('./fixtures');

const HIDE_PW = 'e2e-hide-password-1';

test.describe.configure({ mode: 'serial' });

test('hide an app behind a password and unlock it again', async ({ page }) => {
  await login(page);
  const card = page.locator('[data-app]').first();
  await expect(card).toBeVisible();
  const name = await card.getAttribute('data-app');

  await test.step('hide it', async () => {
    await page.goto(`/#/apps/${name}/settings`);
    await page.getByLabel('Hide password').fill(HIDE_PW);
    await page.locator('[data-action="hide-app"]').click();
    await expect(page.locator('.toast', { hasText: `${name} is hidden` })).toBeVisible();
    await expect(page.locator('[data-card="hide-app"]')).toContainText('hidden behind a password');
  });

  await test.step('hiding it again removes it from the overview', async () => {
    await page.locator('[data-action="lock-app"]').click();
    await expect(page).toHaveURL(/#\/$/);
    await expect(page.locator(`[data-app="${name}"]`)).toHaveCount(0);
  });

  await test.step('a wrong password does not unlock it', async () => {
    await page.locator('[data-action="unlock-app"]').click();
    const dlg = page.locator('dialog[open]');
    await dlg.getByLabel('App name').fill(name);
    await dlg.getByLabel('Hide password').fill('not-the-password');
    await dlg.getByRole('button', { name: 'Unlock' }).click();
    await expect(page.locator('.toast.bad')).toBeVisible();
    await expect(page.locator(`[data-app="${name}"]`)).toHaveCount(0);
  });

  await test.step('the right password shows it with a Hidden badge', async () => {
    await page.locator('[data-action="unlock-app"]').click();
    const dlg = page.locator('dialog[open]');
    await dlg.getByLabel('App name').fill(name);
    await dlg.getByLabel('Hide password').fill(HIDE_PW);
    await dlg.getByRole('button', { name: 'Unlock' }).click();
    await expect(page).toHaveURL(new RegExp(`#/apps/${name}`));
    await expect(page.locator('.page-header [data-hidden-app]')).toBeVisible();
  });

  await test.step('stop hiding it', async () => {
    await page.goto(`/#/apps/${name}/settings`);
    await page.locator('[data-action="unhide-app"]').click();
    await confirm(page, 'Stop hiding');
    await expect(page.locator('.toast', { hasText: 'no longer hidden' })).toBeVisible();
    await page.goto('/#/');
    await expect(page.locator(`[data-app="${name}"]`)).toBeVisible();
    await expect(page.locator(`[data-app="${name}"] [data-hidden-app]`)).toHaveCount(0);
  });
});

test('limit an account to some apps', async ({ page }) => {
  await login(page);
  const name = await page.locator('[data-app]').first().getAttribute('data-app');
  await page.goto('/#/account');
  await page.locator('#user-name').fill('limited');
  await page.locator('#user-role').selectOption('viewer');
  await page.locator('.app-access input[value="some"]').first().check();
  await page.locator(`.app-access input[aria-label="Can see ${name}"]`).first().check();
  await page.locator('[data-action="create-user"]').click();
  await expect(page.locator('tr[data-user="limited"]')).toBeVisible();
  const row = page.locator('tr[data-user="limited"]');
  await expect(row.locator('[data-action="user-apps"]')).toHaveText('1 app');

  await test.step('switch it back to all apps', async () => {
    await row.locator('[data-action="user-apps"]').click();
    const dlg = page.locator('dialog[open]');
    await dlg.getByLabel('All apps').check();
    await dlg.getByRole('button', { name: 'Save' }).click();
    await expect(row.locator('[data-action="user-apps"]')).toHaveText('All apps');
  });

  await test.step('clean up', async () => {
    await row.locator('[data-action="delete-user"]').click();
    await confirm(page, 'Delete');
    await expect(row).toHaveCount(0);
  });
});

test('switch to the list view and restart the selected apps', async ({ page }) => {
  await login(page);
  const first = page.locator('[data-app]').first();
  await expect(first).toBeVisible();
  const name = await first.getAttribute('data-app');

  await page.locator('[data-view="list"]').click();
  await expect(page.locator('table.apps-table')).toBeVisible();
  await page.reload();
  await expect(page.locator('table.apps-table')).toBeVisible();

  await page.locator(`[data-select="${name}"]`).check();
  await expect(page.locator('[data-selected-count]')).toHaveText('1 selected');
  await page.locator('[data-bulk="deploy"]').click();
  await confirm(page, 'Deploy');
  await expect(page.locator('.toast', { hasText: 'queued for deployment' })).toBeVisible();

  // A queued deployment unticks its app.
  await expect(page.locator('[data-selected-count]')).toHaveCount(0);
  await expect(page.locator(`[data-select="${name}"]`)).not.toBeChecked();

  // A row's Delete asks for the app's name first; cancelling keeps the app.
  await page.locator(`tr[data-app="${name}"] [data-action="delete-row"]`).click();
  const dialog = page.locator('dialog[open]');
  await expect(dialog.locator('[data-confirm]')).toBeDisabled();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await expect(page.locator(`tr[data-app="${name}"]`)).toBeVisible();
  await page.locator('[data-view="grid"]').click();
  await expect(page.locator('table.apps-table')).toHaveCount(0);
});

test('events and deployments are paged', async ({ page }) => {
  await login(page);
  await page.goto('/#/events');
  await expect(page.locator('[data-events] li').first()).toBeVisible();
  await page.locator('[data-page-size]').selectOption('25');
  const label = page.locator('[data-page-label]');
  await expect(label).toContainText('1–25 of');
  await page.locator('[data-page="next"]').click();
  await expect(label).toContainText('26–');
  await expect(page.locator('[data-events] li')).not.toHaveCount(0);
  await page.locator('[data-page="prev"]').click();
  await expect(label).toContainText('1–25 of');

  await page.goto('/#/deployments');
  await expect(page.locator('tr[data-deployment]').first()).toBeVisible();
});

test('a virtual group: remove an app, add it back, ungroup, from the overview', async ({ page }) => {
  await login(page);
  await expect(page.locator('[data-app]').nth(1)).toBeVisible();
  const names = [];
  for (const i of [0, 1]) names.push(await page.locator('[data-app]').nth(i).getAttribute('data-app'));
  const second = names[1];
  for (const n of names) await page.locator(`[data-select="${n}"]`).check();
  await page.locator('[data-bulk="group"]').click();
  let dlg = page.locator('dialog[open]');
  // Put the second app first in the deploy order.
  await dlg.locator(`[data-app-name="${second}"] [data-move="up"]`).click();
  await expect(dlg.locator('.order-row').first()).toHaveAttribute('data-app-name', second);
  await dlg.getByLabel('Group name').fill('tmp-virtual');
  await dlg.getByRole('button', { name: 'Create group' }).click();
  const card = page.locator('[data-group="tmp-virtual"]');
  await expect(card).toBeVisible();
  await expect(card.locator('[data-group-usage]')).toContainText(/\d of 2 running · RAM/);

  await test.step('remove one app: it is on its own again', async () => {
    await card.locator(`tr[data-member="${second}"] [data-action="ungroup-app"]`).click();
    await confirm(page, 'Remove');
    await expect(card.locator(`tr[data-member="${second}"]`)).toHaveCount(0);
    await expect(page.locator(`[data-app="${second}"]`)).toBeVisible();
  });

  await test.step('add it back with Add to group', async () => {
    await page.locator(`[data-select="${second}"]`).check();
    await page.locator('[data-bulk="add-to-group"]').click();
    dlg = page.locator('dialog[open]');
    await dlg.getByLabel('Group', { exact: true }).selectOption({ label: 'tmp-virtual' });
    await dlg.getByRole('button', { name: 'Add to group' }).click();
    await expect(card.locator(`tr[data-member="${second}"]`)).toBeVisible();
  });

  await test.step('ungroup: both apps are on their own again', async () => {
    await card.locator('[data-action="ungroup"]').click();
    await confirm(page, 'Ungroup');
    await expect(page.locator('[data-group="tmp-virtual"]')).toHaveCount(0);
    for (const n of names) await expect(page.locator(`[data-app="${n}"]`)).toBeVisible();
  });
});

test('settings: jump menu, and a pasted .env file fills one row per variable', async ({ page }) => {
  await login(page);
  const name = await page.locator('[data-app]').first().getAttribute('data-app');
  await page.goto(`/#/apps/${name}/settings`);
  const nav = page.locator('nav.section-nav');
  await expect(nav).toBeVisible();
  await expect(nav.locator('[data-section]')).toHaveCount(13);
  await nav.locator('[data-section="Delete"]').click();
  await expect(page.locator('[data-card="danger-zone"]')).toBeInViewport();
  await nav.locator('[data-section="Domains"]').click();
  await expect(page.locator('#domains')).toBeInViewport();

  await nav.locator('[data-section="Variables"]').click();
  const env = page.locator('fieldset.env');
  await env.getByRole('button', { name: 'Add variable' }).click();
  const before = await env.locator('.env-row').count();
  await env.locator('.env-row').last().locator('input').first().evaluate((el) => {
    const data = new DataTransfer();
    data.setData('text', '# from Vercel\nPASTED_A=1\nexport PASTED_B="two words"\nPASTED_C=3 # note\nPASTED_D=\'quoted\'\n');
    el.dispatchEvent(new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true }));
  });
  await expect(env.locator('.env-row')).toHaveCount(before - 1 + 4);
  const rows = env.locator('.env-row');
  const last = await rows.count();
  const got = [];
  for (let i = last - 4; i < last; i += 1) {
    const inputs = rows.nth(i).locator('input');
    got.push([await inputs.nth(0).inputValue(), await inputs.nth(1).inputValue()]);
  }
  expect(got).toEqual([['PASTED_A', '1'], ['PASTED_B', 'two words'], ['PASTED_C', '3'], ['PASTED_D', 'quoted']]);
  // Not saved: leave the page as it was.
});
