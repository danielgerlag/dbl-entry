import { test, expect } from '@playwright/test'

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
