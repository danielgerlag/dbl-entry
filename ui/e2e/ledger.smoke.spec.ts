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
