import assert from 'node:assert/strict'
import { it } from 'node:test'
import { expectedKeyReset } from '../src/display.ts'

it('只显示有效的关联基线时间', () => {
  const now = 1_000_000
  const link = {
    key_id: 'key-a',
    account_id: 'account-a',
    created_at: 100,
    baseline: { reset: 2_000_000 },
    paused: false,
    pending: null,
  }
  assert.equal(expectedKeyReset(link, now), 2_000_000)
  assert.equal(expectedKeyReset({ ...link, paused: true }, now), null)
  assert.equal(expectedKeyReset({ ...link, baseline: { reset: now } }, now), null)
})
