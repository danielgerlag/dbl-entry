import { test, expect, type Page } from '@playwright/test'

test('query editor posts a deposit, shows a rejected journal and retains the balance', async ({ page }) => {
  await page.goto('/query')
  const submit = async (script: string) => {
    await page.locator('.fql-editor textarea').fill(script)
    await page.getByRole('button', { name: 'Execute', exact: true }).click()
  }
  const bank = 'smoke' + Date.now()
  const deposit = `CREATE JOURNAL 2024-01-01, 10.01, 'Deposit' DEBIT @${bank}`
  await submit(`CREATE ACCOUNT @${bank} ASSET; CREATE ACCOUNT @${bank}_equity EQUITY;
    ${deposit}, CREDIT @${bank}_equity;`)
  await expect(page.getByRole('heading', { name: /Results .*1 journals/ })).toBeVisible()
  await submit(`${deposit}, CREDIT @${bank}_equity 9.99;`)
  await expect(page.locator('.error-msg')).toContainText(/unbalanced journal/i)
  await submit(`GET balance(@${bank}, 2024-01-02) AS retained;`)
  await expect(page.locator('.card pre').filter({ hasText: /retained:\s*10\.01/ })).toBeVisible()
})

test('journal form reconciles the statement, dashboard, balance sheet and income statement', async ({ page }) => {
  const entity = 'reports' + Date.now()
  await page.clock.install({ time: new Date('2025-05-01T12:00:00Z') })
  const seed = await page.request.post('/fql', {
    data: `CREATE ENTITY '${entity}'; USE ENTITY '${entity}';
      CREATE ACCOUNT @bank ASSET; CREATE ACCOUNT @capital EQUITY; CREATE ACCOUNT @sales INCOME;
      CREATE JOURNAL 2024-01-01, 9007199254740993.01, 'opening' DEBIT @bank, CREDIT @capital;`,
  })
  expect((await seed.json()).success).toBe(true)
  await page.goto('/journals')
  await page.locator('.entity-selector select').selectOption(entity)
  await page.getByPlaceholder('1000').fill('0.02')
  await page.getByPlaceholder('Investment').fill('Small sale')
  await page.getByPlaceholder('bank').first().fill('sales')
  await page.getByPlaceholder('bank').last().fill('bank')
  await page.getByRole('button', { name: 'Create Journal' }).click()
  await expect(page.locator('.success-msg')).toBeVisible()

  const total = '9,007,199,254,740,993.03'
  await page.getByRole('link', { name: 'Accounts' }).click()
  await page.getByRole('cell', { name: 'bank', exact: true }).click()
  await page.getByRole('button', { name: 'Load Statement' }).click()
  await expect(page.getByRole('row').filter({ hasText: 'Small sale' })).toContainText(total)
  await page.getByRole('link', { name: 'Dashboard' }).click()
  await expect(page.locator('.kpi-card .value')).toHaveText(['3', total, total])
  await page.getByRole('link', { name: 'Reports' }).click()
  await expect(page.locator('.grand-total-row span:last-child')).toHaveText([total, total])
  await expect(page.locator('.retained-earnings-row')).toContainText('0.02')
  await page.getByRole('tab', { name: 'Income Statement' }).click()
  await expect(page.locator('.report-body:visible .subtotal-row span:last-child')).toHaveText(['0.02', '0.00'])
  await expect(page.locator('.report-body:visible .grand-total-row')).toContainText('0.02')
})

test('portfolio query preserves historical holdings and calculates realized and unrealized gains', async ({ page }) => {
  const entity = 'portfolio' + Date.now()
  await page.goto('/query')
  await page.locator('.fql-editor textarea').fill(`
    CREATE ENTITY '${entity}'; USE ENTITY '${entity}';
    CREATE RATE Quote; SET RATE Quote 15 2024-01-01;
    CREATE ACCOUNT @fund ASSET UNITS 'Quote'; CREATE ACCOUNT @cash ASSET; CREATE ACCOUNT @gain INCOME;
    CREATE JOURNAL 2024-02-01, 40, 'buy' DEBIT @fund 4 UNITS AT 10, CREDIT @cash;
    SELL 2 UNITS OF @fund AT 15 ON 2024-03-01 METHOD FIFO PROCEEDS @cash GAIN_LOSS @gain DESCRIPTION 'sell';
    GET units(@fund,2024-02-29) AS before_sale, units(@fund,2024-03-01) AS remaining,
        balance(@gain,2024-03-01) AS realized, unrealized_gain(@fund,2024-03-01) AS paper_gain;`)
  await page.getByRole('button', { name: 'Execute', exact: true }).click()
  const result = page.locator('.card pre').filter({ hasText: 'before_sale:' })
  for (const value of [/before_sale:\s*4\b/, /remaining:\s*2\b/, /realized:\s*10\b/, /paper_gain:\s*10\b/]) {
    await expect(result).toContainText(value)
  }
})

test('a late balance sheet cannot overwrite the selected income statement', async ({ page }) => {
  let release!: () => void
  const gate = new Promise<void>(resolve => { release = resolve })
  await page.route('**/api/v1/fql', async route => {
    if (route.request().postData()?.includes('trial_balance')) await gate
    await route.continue()
  })
  const pending = page.waitForRequest(r => !!r.postData()?.includes('trial_balance'))
  await page.goto('/reports')
  await pending
  await page.getByRole('tab', { name: 'Income Statement' }).click()
  await expect(page.locator('.grand-total-row:visible')).toContainText('Net Income')
  const late = page.waitForResponse(r => !!r.request().postData()?.includes('trial_balance'))
  release()
  await (await late).finished()
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))))
  await expect(page.locator('.grand-total-row:visible')).toContainText('Net Income')
})

test('a real NET_INCOME account contributes to revenue and old dashboards cannot replace new ones', async ({ page }) => {
  const first = 'income' + Date.now()
  const second = first + 'Other'
  const seed = await page.request.post('/fql', {
    data: `CREATE ENTITY '${second}'; USE ENTITY '${second}'; CREATE ACCOUNT @other ASSET;
      CREATE ENTITY '${first}'; USE ENTITY '${first}'; CREATE ACCOUNT @bank ASSET;
      CREATE ACCOUNT @NET_INCOME INCOME; CREATE ACCOUNT @fee EXPENSE;
      CREATE JOURNAL 2025-01-01, 100, 'sales' DEBIT @bank, CREDIT @NET_INCOME;
      CREATE JOURNAL 2025-01-01, 25, 'expense' CREDIT @bank, DEBIT @fee;`,
  })
  expect((await seed.json()).success).toBe(true)
  await page.clock.install({ time: new Date('2025-05-01T12:00:00Z') })
  await page.goto('/reports')
  const selector = page.locator('.entity-selector select')
  await selector.selectOption(first)
  await expect(page.locator('.retained-earnings-row')).toContainText('75.00')
  await page.getByRole('tab', { name: 'Income Statement' }).click()
  await expect(page.locator('.report-body:visible .subtotal-row span:last-child')).toHaveText(['100.00', '25.00'])
  await expect(page.locator('.report-body:visible .grand-total-row')).toContainText('75.00')

  let release!: () => void
  const gate = new Promise<void>(resolve => { release = resolve })
  const forFirst = (body: string | null) => body?.includes(`'${first}'`) && body.includes('account_count')
  await page.route('**/api/v1/fql', async route => {
    if (forFirst(route.request().postData())) await gate
    await route.continue()
  })
  const pending = page.waitForRequest(r => !!forFirst(r.postData()))
  await page.getByRole('link', { name: 'Dashboard' }).click()
  await pending
  await selector.selectOption(second)
  const account = page.getByRole('cell', { name: 'other', exact: true })
  await expect(account).toBeVisible()
  const late = page.waitForResponse(r => !!forFirst(r.request().postData()))
  release()
  await (await late).finished()
  await page.waitForLoadState('networkidle')
  await expect(account).toBeVisible()
  await expect(page.locator('.kpi-card .value').first()).toHaveText('1')
})

test('rejected account creation keeps the dialog open for a corrected retry', async ({ page }) => {
  const id = 'existing' + Date.now()
  const seed = await page.request.post('/fql', { data: `CREATE ACCOUNT @${id} ASSET;` })
  expect((await seed.json()).success).toBe(true)
  await page.goto('/accounts')
  await page.getByRole('button', { name: 'Create Account' }).click()
  const dialog = page.getByRole('dialog', { name: 'Create Account' })
  const input = dialog.getByPlaceholder('e.g. bank')
  const submit = dialog.getByRole('button', { name: 'Create', exact: true })
  await input.fill(id)
  await submit.click()
  await expect(page.locator('.p-toast-detail')).toContainText(`account already exists: ${id}`)
  await expect(page.getByText('Account created', { exact: true })).toHaveCount(0)
  await expect(input).toHaveValue(id)
  await input.fill(id + 'new')
  await submit.click()
  await expect(dialog).toBeHidden()
  await expect(page.getByText('Account created', { exact: true })).toBeVisible()
  await expect(page.getByRole('cell', { name: id + 'new', exact: true })).toBeVisible()
})

test('REST reports require a complete dimension filter', async ({ request }) => {
  const id = 'scope' + Date.now()
  const seed = await request.post('/fql', { data: `CREATE ACCOUNT @${id} ASSET; CREATE ACCOUNT @${id}Eq EQUITY;
    CREATE JOURNAL 2024-01-01, 10, 'first' FOR Project='A' DEBIT @${id}, CREDIT @${id}Eq;
    CREATE JOURNAL 2024-01-01, 20, 'second' FOR Project='B' DEBIT @${id}, CREDIT @${id}Eq;` })
  expect((await seed.json()).success).toBe(true)
  for (const route of ['balance?date=2024-12-31', 'statement?from=2024-01-01&to=2024-12-31']) {
    const url = `/api/accounts/${id}/${route}`
    for (const half of ['dimension_key=Project', 'dimension_value=A']) {
      expect((await request.get(url + '&' + half)).status()).toBe(400)
    }
    const all = await (await request.get(url)).json()
    const filtered = await (await request.get(url + '&dimension_key=Project&dimension_value=A')).json()
    if (route.startsWith('balance')) {
      expect(all.data.trim()).toBe('result: 30')
      expect(filtered.data.trim()).toBe('result: 10')
    } else {
      expect(all.data).toContain('second')
      expect(filtered.data).toContain('first')
      expect(filtered.data).not.toContain('second')
    }
  }
})

// Gate a real request and wait for the browser to render its late response.
async function delayFql(page: Page, fragment: string, path = '**/api/v1/fql') {
  let release!: () => void
  const gate = new Promise<void>(resolve => { release = resolve })
  const matches = (body: string | null) => !!body?.includes(fragment)
  const blocked = page.waitForRequest(req => matches(req.postData()))
  await page.route(path, async route => {
    if (matches(route.request().postData())) await gate
    await route.continue()
  })
  return {
    blocked,
    async finish() {
      const response = page.waitForResponse(res => matches(res.request().postData()))
      release()
      await (await response).body()
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))))
      await page.unroute(path)
    },
  }
}

test('account and statement responses stay with the correct book and filter', async ({ page }) => {
  const a = 'accounts' + Date.now()
  const b = a + 'Other'
  const seed = await page.request.post('/fql', { data: `CREATE ENTITY '${a}'; USE ENTITY '${a}';
    CREATE ACCOUNT @first ASSET; CREATE ACCOUNT @second ASSET; CREATE ACCOUNT @equity EQUITY;
    CREATE JOURNAL 2025-01-01, 98, 'first-only' DEBIT @first, CREDIT @equity;
    CREATE JOURNAL 2025-01-01, 33, 'second-only' FOR Project='A' DEBIT @second, CREDIT @equity;
    CREATE ENTITY '${b}'; USE ENTITY '${b}'; CREATE ACCOUNT @other ASSET;` })
  expect((await seed.json()).success).toBe(true)
  await page.clock.install({ time: new Date('2025-03-02T12:00:00Z') })
  await page.goto('/accounts')
  const entity = page.locator('.entity-selector select')
  const cell = (name: string) => page.getByRole('cell', { name, exact: true })
  const list = await delayFql(page, `'${a}'`)
  await entity.selectOption(a)
  await list.blocked
  await entity.selectOption(b)
  await expect(cell('other')).toBeVisible()
  await list.finish()
  await expect(cell('other')).toBeVisible()
  await expect(cell('first')).toHaveCount(0)

  // Keep the last successful list on a failed same-book refresh.
  await page.route('**/api/v1/fql', route => route.abort(), { times: 1 })
  await page.getByRole('button', { name: 'Refresh' }).click()
  await expect(page.getByText('Failed to load accounts', { exact: true })).toBeVisible()
  await expect(cell('other')).toBeVisible()

  const create = await delayFql(page, 'CREATE ACCOUNT @late', '**/fql')
  await page.getByRole('button', { name: 'Create Account' }).click()
  const dialog = page.getByRole('dialog', { name: 'Create Account' })
  await dialog.getByPlaceholder('e.g. bank').fill('late')
  const submit = dialog.getByRole('button', { name: 'Create', exact: true })
  await submit.click()
  await create.blocked
  await expect(submit).toBeDisabled()
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await entity.selectOption(a)
  await cell('first').click()
  const load = page.getByRole('button', { name: 'Load Statement' })
  const stmt = await delayFql(page, 'statement(@first')
  await load.click()
  await stmt.blocked
  await cell('second').click()
  await stmt.finish()
  await expect(cell('first-only')).toHaveCount(0)
  await page.getByPlaceholder('e.g. Customer').fill('Project')
  await expect(load).toBeDisabled()
  await page.getByPlaceholder('e.g. Acme').fill('A')
  const refresh = await delayFql(page, 'trial_balance(')
  await page.getByRole('button', { name: 'Refresh' }).click()
  await refresh.blocked
  await load.click()
  await expect(cell('second-only')).toBeVisible()
  await refresh.finish()
  await expect(cell('second-only')).toBeVisible()
  await create.finish()
  await expect(page.getByText('Account created', { exact: true })).toHaveCount(0)
  await expect(cell('second-only')).toBeVisible()
  await page.getByPlaceholder('e.g. Customer').clear()
  await expect(cell('second-only')).toHaveCount(0)
  await expect(load).toBeDisabled()

  // A save that finishes after returning to its book still updates the list.
  const returning = await delayFql(page, 'CREATE ACCOUNT @returning', '**/fql')
  const open = page.getByRole('button', { name: 'Create Account' })
  await open.click()
  await dialog.getByPlaceholder('e.g. bank').fill('returning')
  await submit.click()
  await returning.blocked
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await entity.selectOption(b)
  await expect(cell('other')).toBeVisible()
  await entity.selectOption(a)
  await expect(cell('second')).toBeVisible()
  await expect(open).toBeDisabled()
  await returning.finish()
  await expect(cell('returning')).toBeVisible()
  await expect(open).toBeEnabled()
  await expect(page.getByText('Account created', { exact: true })).toHaveCount(0)
  await cell('second').click()

  // The statement will be empty, but its notification belongs to this view.
  await page.getByPlaceholder('e.g. Customer').fill('Project')
  await page.getByPlaceholder('e.g. Acme').fill('missing')
  const empty = await delayFql(page, 'statement(@second')
  await load.click()
  await empty.blocked
  await page.getByRole('link', { name: 'Rates' }).click()
  await expect(page.getByRole('heading', { name: 'Rates', exact: true })).toBeVisible()
  await empty.finish()
  await expect(page.getByText('No transactions', { exact: true })).toHaveCount(0)
})

test('rate results clear on edits and ignore late responses after switching books', async ({ page }) => {
  const a = 'rates' + Date.now()
  const b = a + 'Other'
  const seed = await page.request.post('/fql', { data: `CREATE ENTITY '${a}'; USE ENTITY '${a}';
    CREATE RATE Eur; SET RATE Eur 0.8 2024-01-01; CREATE RATE Jpy; SET RATE Jpy 150 2024-01-01;
    CREATE ENTITY '${b}'; USE ENTITY '${b}'; CREATE RATE Eur; SET RATE Eur 0.6 2024-01-01;` })
  expect((await seed.json()).success).toBe(true)
  await page.clock.install({ time: new Date('2025-03-02T12:00:00Z') })
  await page.goto('/rates')
  const entity = page.locator('.entity-selector select')
  await entity.selectOption(a)
  const id = page.getByPlaceholder('usd_eur', { exact: true })
  const lookup = page.getByRole('button', { name: 'Look Up' })
  const result = page.locator('.card').filter({ has: page.getByRole('heading', { name: 'Look Up Rate' }) }).locator('.card')
  await id.fill('Eur')
  await lookup.click()
  await expect(result).toContainText('0.8')
  await id.fill('Jpy')
  await expect(result).toHaveCount(0)
  await lookup.click()
  await expect(result).toContainText('150')
  const pending = await delayFql(page, `'${a}'`)
  await id.fill('Eur')
  await lookup.click()
  await pending.blocked
  await entity.selectOption(b)
  await lookup.click()
  await expect(result).toContainText('0.6')
  await pending.finish()
  await expect(result).toContainText('0.6')
  await entity.selectOption(a)
  await expect(result).toHaveCount(0)

  const saving = await delayFql(page, 'SET RATE Eur', '**/fql')
  await page.getByPlaceholder('prime', { exact: true }).fill('Eur')
  await page.getByPlaceholder('0.05').fill('0.9')
  const set = page.getByRole('button', { name: 'Set', exact: true })
  await set.click()
  await saving.blocked
  await expect(set).toBeDisabled()
  await entity.selectOption(b)
  await lookup.click()
  await expect(result).toContainText('0.6')
  await saving.finish()
  await expect(result).toContainText('0.6')
  await expect(page.getByText('Rate updated', { exact: true })).toHaveCount(0)
  await expect(set).toBeEnabled()
  await page.getByPlaceholder('prime', { exact: true }).fill(' Eur ')
  await set.click()
  await expect(page.getByText('Rate updated', { exact: true })).toBeVisible()
  await expect(result).toHaveCount(0)
  await lookup.click()
  await expect(result).toContainText('0.9')
})
