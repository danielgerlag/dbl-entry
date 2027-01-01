// Rust Decimal has at most 28 fractional digits. Keep all of them, even when
// combining differently scaled balances or cancelling large opposing amounts.
const scale = 28
const cent = 10n ** BigInt(scale - 2)

export function amount(value?: string | null): bigint {
  if (value == null || value === '') return 0n // unused debit or credit side
  if (!/^-?\d+(?:\.\d{1,28})?$/.test(value)) throw new Error('Invalid ledger amount')
  const [whole, fraction = ''] = value.split('.')
  return BigInt(whole + fraction.padEnd(scale, '0'))
}

export function sumAmounts(values: (string | undefined)[]): bigint {
  return values.reduce<bigint>((sum, value) => sum + amount(value), 0n)
}

// Only round at display time, with ties to even.
export function formatMoney(value?: string | bigint | null): string {
  if (value == null || value === '') return ''
  const n = typeof value === 'bigint' ? value : amount(value)
  const magnitude = n < 0n ? -n : n
  let cents = magnitude / cent
  const twiceRemainder = (magnitude % cent) * 2n
  if (twiceRemainder > cent || (twiceRemainder === cent && cents % 2n !== 0n)) cents++
  const sign = n < 0n && cents !== 0n ? '-' : ''
  return sign + (cents / 100n).toLocaleString('en-US') + '.' + String(cents % 100n).padStart(2, '0')
}
