<template>
  <div>
    <div class="page-header">
      <h1>Rates</h1>
    </div>

    <div class="grid-2">
      <div class="card">
        <h3>Create Rate</h3>
        <div class="form-row">
          <div class="form-field" style="flex: 1;">
            <label>Rate ID</label>
            <InputText v-model="newRateId" placeholder="e.g. prime, usd_eur" />
          </div>
          <Button label="Create" icon="pi pi-plus" @click="doCreateRate" />
        </div>
        <div v-if="createMsg" :class="createMsg.startsWith('✓') ? 'card' : 'error-msg'" style="margin-top: 0.5rem;">
          {{ createMsg }}
        </div>
      </div>

      <div class="card">
        <h3>Set Rate Value</h3>
        <div class="form-row">
          <div class="form-field">
            <label>Rate ID</label>
            <InputText v-model="setRateId" placeholder="prime" />
          </div>
          <div class="form-field">
            <label>Value</label>
            <InputText v-model="setRateValue" placeholder="0.05" />
          </div>
          <div class="form-field">
            <label>Date</label>
            <DatePicker v-model="setRateDate" dateFormat="yy-mm-dd" showIcon />
          </div>
          <Button :disabled="saving" label="Set" icon="pi pi-check" @click="doSetRate" />
        </div>
        <div v-if="setMsg" :class="setMsg.startsWith('✓') ? 'card' : 'error-msg'" style="margin-top: 0.5rem;">
          {{ setMsg }}
        </div>
      </div>
    </div>

    <div class="card">
      <h3>Look Up Rate</h3>
      <div class="form-row">
        <div class="form-field">
          <label>Rate ID</label>
          <InputText v-model="lookupId" placeholder="usd_eur" />
        </div>
        <div class="form-field">
          <label>Date</label>
          <DatePicker v-model="lookupDate" dateFormat="yy-mm-dd" showIcon />
        </div>
        <Button :disabled="!lookupId || !lookupDate" label="Look Up" icon="pi pi-search" @click="doLookup" />
      </div>
      <div v-if="lookupResult !== null" class="card" style="margin-top: 0.5rem;">
        <strong>{{ lookupId }}</strong> at {{ formatDate(lookupDate) }}: <strong>{{ lookupResult }}</strong>
      </div>
    </div>
  </div>
</template>

<script lang="ts">
import { shallowRef } from 'vue'

// A save can outlive this view. Keep writes serialized across route changes
// and notify the currently mounted lookup when a quote changes.
const saving = shallowRef(false)
const lastSaved = shallowRef<{ entity: string, id: string, date: string }>()
</script>

<script setup lang="ts">
import { onBeforeUnmount, ref, watch } from 'vue'
import { executeFql, executeFqlV1, errorMessage, getResultValue, escapeFql } from '../api/client'
import { useEntityStore } from '../stores/entity'
import Button from 'primevue/button'
import InputText from 'primevue/inputtext'
import DatePicker from 'primevue/datepicker'
import { useToast } from 'primevue/usetoast'

const toast = useToast()
const entityStore = useEntityStore()
const newRateId = ref('')
const createMsg = ref('')
const setRateId = ref('')
const setRateValue = ref('')
const setRateDate = ref(new Date())
const setMsg = ref('')
const lookupId = ref('')
const lookupDate = ref(new Date())
const lookupResult = ref<string | null>(null)

let lookupRequest = 0
let saveRequest = 0
let createRequest = 0

function clearLookup() {
  ++lookupRequest
  lookupResult.value = null
}

function resetRequests() {
  clearLookup()
  ++saveRequest
  ++createRequest
  setMsg.value = ''
  createMsg.value = ''
}

watch([lookupId, lookupDate], clearLookup, { flush: 'sync' })
watch(() => entityStore.activeEntity, resetRequests, { flush: 'sync' })
onBeforeUnmount(resetRequests)

function formatDate(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
}

async function doCreateRate() {
  const id = newRateId.value
  if (!id) return
  const request = ++createRequest
  try {
    const resp = await executeFql(`CREATE RATE ${id};`, entityStore.activeEntity)
    if (request !== createRequest) return
    createMsg.value = resp.success ? `✓ Rate "${id}" created` : resp.error || 'Error'
    if (resp.success) toast.add({ severity: 'success', summary: 'Rate created', detail: id, life: 3000 })
  } catch (e: any) {
    if (request !== createRequest) return
    createMsg.value = e.message
    toast.add({ severity: 'error', summary: 'Failed to create rate', detail: e.message, life: 5000 })
  }
}

async function doSetRate() {
  const entity = entityStore.activeEntity
  const id = setRateId.value.trim()
  const value = setRateValue.value
  if (saving.value || !id || !value || !setRateDate.value) return
  saving.value = true
  setMsg.value = ''
  const date = formatDate(setRateDate.value)
  const request = ++saveRequest
  try {
    const resp = await executeFql(`SET RATE ${id} ${value} ${date};`, entity)
    if (resp.success) lastSaved.value = { entity, id, date }
    if (request !== saveRequest) return
    setMsg.value = resp.success ? `✓ Rate set: ${id} = ${value} on ${date}` : resp.error || 'Error'
    if (resp.success) toast.add({ severity: 'success', summary: 'Rate updated', detail: `${id} = ${value}`, life: 3000 })
  } catch (e: any) {
    if (request !== saveRequest) return
    setMsg.value = e.message
    toast.add({ severity: 'error', summary: 'Failed to set rate', detail: e.message, life: 5000 })
  } finally {
    saving.value = false
  }
}

watch(lastSaved, saved => {
  if (saved && entityStore.activeEntity === saved.entity && lookupId.value === saved.id &&
      lookupDate.value && formatDate(lookupDate.value) >= saved.date) {
    clearLookup()
  }
}, { flush: 'sync' })

async function doLookup() {
  if (!lookupId.value || !lookupDate.value) return
  clearLookup()
  const request = lookupRequest
  const date = formatDate(lookupDate.value)
  try {
    const resp = await executeFqlV1(`GET fx_rate('${escapeFql(lookupId.value)}', ${date}) AS rate`, entityStore.activeEntity)
    if (request !== lookupRequest) return
    if (resp.success) {
      const rateVal = getResultValue(resp, 'rate')
      if (rateVal && rateVal.type === 'money') {
        lookupResult.value = rateVal.value
      } else if (rateVal && rateVal.type === 'string') {
        lookupResult.value = rateVal.value
      } else {
        lookupResult.value = 'Not found'
      }
    } else {
      lookupResult.value = errorMessage(resp.error, 'Not found')
    }
  } catch (e: any) {
    if (request !== lookupRequest) return
    lookupResult.value = null
    toast.add({ severity: 'error', summary: 'Lookup failed', detail: e.message, life: 5000 })
  }
}
</script>
