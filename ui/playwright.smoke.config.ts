import { defineConfig } from '@playwright/test'

export default defineConfig({
  testDir: './e2e',
  testMatch: 'ledger.smoke.spec.ts',
  use: {
    baseURL: 'http://127.0.0.1:5173',
    launchOptions: { executablePath: process.env.CHROMIUM_PATH },
  },
  webServer: {
    command: 'npm run preview -- --host 127.0.0.1 --port 5173 --strictPort',
    url: 'http://127.0.0.1:5173/health',
    env: { DBLENTRY_API_URL: process.env.DBLENTRY_API_URL || 'http://127.0.0.1:3001' },
  },
})
