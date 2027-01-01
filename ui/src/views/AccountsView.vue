<template>
  <div>
    <div class="page-header">
      <h1>Accounts</h1>
    </div>

    <div class="card">
      <div class="toolbar">
        <Button :disabled="creating" label="Create Account" icon="pi pi-plus" @click="showCreate = true" />
        <Button label="Refresh" icon="pi pi-refresh" severity="secondary" @click="loadAccounts" />
      </div>

      <DataTable :value="accounts" stripedRows size="small" :loading="loading"
                 dataKey="account_id" selectionMode="single" v-model:selection="selectedAccount">
        <template #empty>
          <div class="empty-state">{{ loadFailed ? 'Could not load accounts.' : 'No accounts found. Create one to get started.' }}</div>
        </template>
        <Column field="account_id" header="Account" sortable />
        <Column field="debit" header="Debit" sortable>
          <template #body="{ data }">{{ formatMoney(data.debit) }}</template>
        </Column>
        <Column field="credit" header="Credit" sortable>
          <template #body="{ data }">{{ formatMoney(data.credit) }}</template>
        </Column>
      </DataTable>
    </div>

    <!-- Account Detail -->
    <div v-if="selectedAccount" class="card">
      <h3>{{ selectedAccount.account_id }}</h3>

      <div class="form-row">
        <div class="form-field">
          <label>From</label>
          <DatePicker v-model="stmtFrom" dateFormat="yy-mm-dd" showIcon />
        </div>
        <div class="form-field">
          <label>To</label>
          <DatePicker v-model="stmtTo" dateFormat="yy-mm-dd" showIcon />
        </div>
        <div class="form-field">
          <label>Dimension Key</label>
          <InputText v-model="dimKey" placeholder="e.g. Customer" />
        </div>
        <div class="form-field">
          <label>Dimension Value</label>
          <InputText v-model="dimValue" placeholder="e.g. Acme" />
        </div>
        <Button label="Load Statement" icon="pi pi-search" @click="loadStatement" :loading="stmtLoading" :disabled="!canLoadStatement" />
      </div>

      <small v-if="!validFilter" role="alert">Enter both dimension fields or clear both. A key starts with a letter and uses letters, digits or underscores.</small>

      <DataTable :value="statement" stripedRows size="small" v-if="statement.length > 0 || stmtLoading" :loading="stmtLoading">
        <Column field="date" header="Date" />
        <Column field="description" header="Description" />
        <Column field="amount" header="Amount">
          <template #body="{ data }">{{ formatMoney(data.amount) }}</template>
        </Column>
        <Column field="balance" header="Balance">
          <template #body="{ data }">{{ formatMoney(data.balance) }}</template>
        </Column>
      </DataTable>
    </div>

    <!-- Create Dialog -->
    <Dialog v-model:visible="showCreate" header="Create Account" :modal="true" :style="{ width: '400px' }">
      <div class="form-field" style="margin-bottom: 0.75rem;">
        <label>Account ID</label>
        <InputText :disabled="creating" v-model="newId" placeholder="e.g. bank" />
      </div>
      <div class="form-field" style="margin-bottom: 0.75rem;">
        <label>Account Type</label>
        <Select :disabled="creating" v-model="newType" :options="accountTypes" placeholder="Select type" />
      </div>
      <template #footer>
        <Button label="Cancel" severity="secondary" @click="showCreate = false" />
        <Button :disabled="creating" label="Create" icon="pi pi-check" @click="doCreate" />
      </template>
    </Dialog>
  </div>
</template>

<script lang="ts">
import { reactive, shallowRef } from 'vue'

// Writes outlive navigation. Block duplicate submissions per book and let
// the currently mounted view refresh if its book receives a new account.
const creatingBooks = reactive(new Set<string>())
const accountCreated = shallowRef<{ entity: string }>()
</script>

<script setup lang="ts">
import { formatMoney } from '../lib/money'
import { computed, ref, onBeforeUnmount, watch } from 'vue'
import { executeFql, executeFqlV1, errorMessage, getResultValue, escapeFql, type TrialBalanceItemDto, type StatementTxnDto } from '../api/client'
import { useEntityStore } from '../stores/entity'
import DataTable from 'primevue/datatable'
import Column from 'primevue/column'
import Button from 'primevue/button'
import Dialog from 'primevue/dialog'
import InputText from 'primevue/inputtext'
import Select from 'primevue/select'
import DatePicker from 'primevue/datepicker'
import { useToast } from 'primevue/usetoast'

const toast = useToast()
const entityStore = useEntityStore()
const accounts = ref<TrialBalanceItemDto[]>([])
const loading = ref(false)
const selectedAccount = ref<TrialBalanceItemDto | null>(null)
const statement = ref<StatementTxnDto[]>([])
const stmtLoading = ref(false)
const showCreate = ref(false)
const creating = computed(() => creatingBooks.has(entityStore.activeEntity))
const newId = ref('')
const newType = ref('ASSET')
const accountTypes = ['ASSET', 'LIABILITY', 'EQUITY', 'INCOME', 'EXPENSE']
const stmtFrom = ref(new Date(new Date().getFullYear() - 2, 0, 1))
const stmtTo = ref(new Date())
const dimKey = ref('')
const dimValue = ref('')

function formatDate(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
}

const loadFailed = ref(false)
let createRequest = 0
let accountsRequest = 0
let statementRequest = 0
const validFilter = computed(() =>
  (!dimKey.value && !dimValue.value) ||
  (/^[A-Za-z][A-Za-z0-9_]*$/.test(dimKey.value) && !!dimValue.value))
const canLoadStatement = computed(() => validFilter.value && !!stmtFrom.value && !!stmtTo.value)

watch([() => selectedAccount.value?.account_id, stmtFrom, stmtTo, dimKey, dimValue], () => {
  ++statementRequest
  statement.value = []
  stmtLoading.value = false
}, { flush: 'sync' })

async function loadAccounts() {
  const request = ++accountsRequest
  loading.value = true
  try {
    const today = formatDate(new Date())
    const resp = await executeFqlV1(`GET trial_balance(${today}) AS tb`, entityStore.activeEntity)
    if (request !== accountsRequest) return
    if (!resp.success) throw new Error(errorMessage(resp.error, 'Could not load accounts'))
    const tbVal = getResultValue(resp, 'tb')
    if (tbVal?.type !== 'trial_balance') throw new Error('Missing trial balance')
    loadFailed.value = false
    const selectedId = selectedAccount.value?.account_id
    accounts.value = tbVal.value
    selectedAccount.value = accounts.value.find(row => row.account_id === selectedId) ?? null
  } catch (e: any) {
    if (request !== accountsRequest) return
    loadFailed.value = true
    toast.add({ severity: 'error', summary: 'Failed to load accounts', detail: e.message, life: 5000 })
  } finally {
    if (request === accountsRequest) loading.value = false
  }
}

async function loadStatement() {
  if (!selectedAccount.value || !canLoadStatement.value) return
  const request = ++statementRequest
  statement.value = []
  const id = selectedAccount.value.account_id
  const from = formatDate(stmtFrom.value)
  const to = formatDate(stmtTo.value)
  let dim = ''
  if (dimKey.value && dimValue.value) {
    dim = `, ${dimKey.value}='${escapeFql(dimValue.value)}'`
  }
  stmtLoading.value = true
  try {
    const resp = await executeFqlV1(`GET statement(@${id}, ${from}, ${to}${dim}) AS stmt`, entityStore.activeEntity)
    if (request !== statementRequest) return
    if (resp.success) {
      const stmtVal = getResultValue(resp, 'stmt')
      if (stmtVal && stmtVal.type === 'statement') {
        statement.value = stmtVal.value
        if (statement.value.length === 0) {
          toast.add({ severity: 'info', summary: 'No transactions', detail: `No entries found for @${id} in this period`, life: 3000 })
        }
      }
    } else {
      toast.add({ severity: 'error', summary: 'Statement error', detail: errorMessage(resp.error, 'Unknown error'), life: 5000 })
    }
  } catch (e: any) {
    if (request !== statementRequest) return
    toast.add({ severity: 'error', summary: 'Failed to load statement', detail: e.message, life: 5000 })
  } finally {
    if (request === statementRequest) stmtLoading.value = false
  }
}

async function doCreate() {
  const id = newId.value
  const type = newType.value
  if (!id || creating.value) return
  const entity = entityStore.activeEntity
  creatingBooks.add(entity)
  const request = ++createRequest
  try {
    const response = await executeFql(`CREATE ACCOUNT @${id} ${type};`, entity)
    if (response.success) accountCreated.value = { entity }
    if (request !== createRequest) return
    if (!response.success) throw new Error(errorMessage(response.error, 'Could not create account'))
    toast.add({ severity: 'success', summary: 'Account created', detail: `@${id} (${type})`, life: 3000 })
    showCreate.value = false
    newId.value = ''
  } catch (e: any) {
    if (request !== createRequest) return
    toast.add({ severity: 'error', summary: 'Error', detail: e.message, life: 5000 })
  } finally {
    creatingBooks.delete(entity)
  }
}

function invalidateRequests() {
  ++createRequest
  ++accountsRequest
  ++statementRequest
}

watch(accountCreated, created => {
  if (created?.entity === entityStore.activeEntity) void loadAccounts()
}, { flush: 'sync' })

onBeforeUnmount(invalidateRequests)
watch(() => entityStore.activeEntity, () => {
  invalidateRequests()
  accounts.value = []
  loadFailed.value = false
  selectedAccount.value = null
  showCreate.value = false
  newId.value = ''
  void loadAccounts()
}, { flush: 'sync', immediate: true })
</script>
