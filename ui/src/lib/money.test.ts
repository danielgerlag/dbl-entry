import { describe, expect, it } from 'vitest'
import { amount, sumAmounts, formatMoney } from './money'

describe('ledger amounts', () => {
  it('preserves cents beyond the safe integer range and through cancellation', () => {
    const total = sumAmounts(['9007199254740993.01', '0.02', undefined])
    expect(formatMoney(total)).toBe('9,007,199,254,740,993.03')
    expect(total + amount('-9007199254740993')).toBe(amount('0.03'))
    expect(formatMoney('79228162514264337593543950335')).toBe('79,228,162,514,264,337,593,543,950,335.00')
  })
  it('rounds once after summation, using all 28 decimal places', () => {
    expect(formatMoney(sumAmounts(['0.005', '0.005']))).toBe('0.01')
    expect(formatMoney('1.005')).toBe('1.00')
    expect(formatMoney('1.0050000000000000000000000001')).toBe('1.01')
    expect(formatMoney('-0.015')).toBe('-0.02')
    expect(formatMoney('-0.005')).toBe('0.00')
    expect(formatMoney('999.999')).toBe('1,000.00')
  })
  it('distinguishes empty cells from invalid amounts', () => {
    expect(formatMoney(null)).toBe('')
    expect(formatMoney('0')).toBe('0.00')
    expect(() => amount('12.34USD')).toThrow()
    expect(() => amount('0.' + '0'.repeat(29))).toThrow()
  })
})
