import { beforeEach, expect, it, vi } from 'vitest'
import { createPinia, setActivePinia } from 'pinia'
import { executeFqlV1, type FqlResponseV1 } from '../api/client'
import { useDblEntryStore } from './dblentry'
import { useEntityStore } from './entity'

vi.mock('../api/client', async importOriginal => ({
  ...await importOriginal<typeof import('../api/client')>(),
  executeFqlV1: vi.fn(),
}))

function response(id: string): FqlResponseV1 {
  return {
    success: true,
    metadata: { statements_executed: 1, journals_created: 0 },
    results: [
      { name: 'tb', value: { type: 'trial_balance', value: [
        { account_id: id, account_type: 'asset', balance: '1' },
      ] } },
      { name: 'count', value: { type: 'int', value: 1 } },
    ],
  }
}

function pending() {
  let resolve!: (value: FqlResponseV1) => void
  let reject!: (error: Error) => void
  vi.mocked(executeFqlV1).mockReturnValueOnce(new Promise((ok, fail) => {
    resolve = ok
    reject = fail
  }))
  return { resolve, reject }
}

beforeEach(() => {
  setActivePinia(createPinia())
  vi.resetAllMocks()
})

it.each(['entity', 'date', 'refresh'])('ignores out-of-order responses after %s changes', async change => {
  const store = useDblEntryStore()
  const old = pending()
  const first = store.fetchDashboard()
  if (change === 'entity') useEntityStore().setActiveEntity('new')
  if (change === 'date') store.effectiveDate = '2020-02-01'
  vi.mocked(executeFqlV1).mockResolvedValueOnce(response('current'))
  await store.fetchDashboard()
  old.resolve(response('old'))
  await first
  expect(store.trialBalance[0]?.account_id).toBe('current')
  expect(store.accountCount).toBe(1)
  expect(store.loading).toBe(false)
})

it('clears stale data and ignores failures from superseded requests', async () => {
  const store = useDblEntryStore()
  vi.mocked(executeFqlV1).mockResolvedValueOnce(response('previous'))
  await store.fetchDashboard()
  useEntityStore().setActiveEntity('other')
  expect(store.trialBalance).toEqual([])
  expect(store.accountCount).toBe(0)
  const old = pending()
  const first = store.fetchDashboard()
  const current = pending()
  const second = store.fetchDashboard()
  old.reject(new Error('old error'))
  await first
  expect(store.error).toBeNull()
  expect(store.loading).toBe(true)
  current.resolve({ ...response('ignore'), success: false, error: { code: 'ACCOUNT_NOT_FOUND', message: 'failed' } })
  await second
  expect(store.error).toBe('failed')
  expect(store.trialBalance).toEqual([])
  expect(store.accountCount).toBe(0)
  expect(store.loading).toBe(false)
})

it('supports legacy string errors and a missing error message', async () => {
  const store = useDblEntryStore()
  vi.mocked(executeFqlV1).mockResolvedValueOnce({ ...response('unused'), success: false, error: 'legacy error' })
  await store.fetchDashboard()
  expect(store.error).toBe('legacy error')
  vi.mocked(executeFqlV1).mockResolvedValueOnce({ ...response('unused'), success: false })
  await store.fetchDashboard()
  expect(store.error).toBe('Dashboard request failed')
})
