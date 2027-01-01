# Vue 3 + TypeScript + Vite

This template should help get you started developing with Vue 3 and TypeScript in Vite. The template uses Vue 3 `<script setup>` SFCs, check out the [script setup docs](https://v3.vuejs.org/api/sfc-script-setup.html#sfc-script-setup) to learn more.

Learn more about the recommended Project Setup and IDE Support in the [Vue Docs TypeScript Guide](https://vuejs.org/guide/typescript/overview.html#project-setup).

## Regression checks

Run `npm ci`, `npm test` and `npm run build` in this directory. For the browser
smoke test, run `npx playwright install chromium` and start a disposable
DblEntry server on 127.0.0.1 port 3001. Then run `npm run test:smoke`.
Playwright serves the production build on port 5173 and writes test accounts
and a journal. CI uses a fresh container running the packaged service.
