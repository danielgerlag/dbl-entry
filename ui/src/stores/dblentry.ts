import { defineStore } from 'pinia'
import { ref, watch } from 'vue'
import { executeFqlV1, getResultValue, type TrialBalanceItemDto } from '../api/client'
import { useEntityStore } from './entity'

export const useDblEntryStore = defineStore('dblentry', () => {
  const trialBalance = ref<TrialBalanceItemDto[]>([])
  const accountCount = ref(0)
  const loading = ref(false)
  const error = ref<string | null>(null)
  const effectiveDate = ref(new Date().toISOString().slice(0, 10))
  const entityStore = useEntityStore()
  let latest = 0

  function invalidate() {
    latest++
    trialBalance.value = []
    accountCount.value = 0
    loading.value = false
    error.value = null
  }

  // Invalidate synchronously even if the view has unmounted or a date
  // changes twice before the next render.
  watch([() => entityStore.activeEntity, effectiveDate], invalidate, { flush: 'sync' })

  async function fetchDashboard() {
    invalidate()
    const request = latest
    loading.value = true
    try {
      const resp = await executeFqlV1(
        `GET trial_balance(${effectiveDate.value}) AS tb, account_count() AS count`,
        entityStore.activeEntity
      )
      if (request !== latest) return
      if (!resp.success) {
        error.value = typeof resp.error === 'string' ? resp.error : 'Dashboard request failed'
        return
      }
      const tb = getResultValue(resp, 'tb')
      const count = getResultValue(resp, 'count')
      if (tb?.type !== 'trial_balance' || count?.type !== 'int') {
        error.value = 'Incomplete dashboard response'
        return
      }
      trialBalance.value = tb.value
      accountCount.value = count.value
    } catch (e) {
      if (request === latest) error.value = e instanceof Error ? e.message : 'Dashboard request failed'
    } finally {
      if (request === latest) loading.value = false
    }
  }

  return { trialBalance, accountCount, loading, error, effectiveDate, fetchDashboard }
})
