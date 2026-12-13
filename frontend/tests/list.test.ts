import type { ListItem } from '../src/list.ts'
import assert from 'node:assert/strict'
import { it } from 'node:test'
import { filterAndSort, paginate } from '../src/list.ts'

const items: ListItem[] = [
  { id: '3', name: 'Key 10', account: 'z@example.test', accountSearch: 'Team Gamma z@example.test acct-3', created: 100, reset: null, status: '禁用' },
  { id: '1', name: 'Key 2', account: 'b@example.test', accountSearch: 'Team Beta b@example.test acct-1', created: 300, reset: 300, status: '正常' },
  { id: '2', name: 'Key 1', account: 'a@example.test', accountSearch: 'Team Alpha a@example.test acct-2', created: 200, reset: 100, status: '异常' },
]
const ids = (rows: ListItem[]) => rows.map(row => row.id)

it('搜索名称及账号名称、邮箱和 ID，忽略大小写及首尾空白', () => {
  for (const query of [' key 10 ', 'GAMMA', 'Z@EXAMPLE', 'acct-3'])
    assert.deepEqual(ids(filterAndSort(items, query)), ['3'])
  assert.deepEqual(filterAndSort(items, 'not-found'), [])
  assert.deepEqual(ids(filterAndSort(items, '  ')), ['1', '2', '3'])
})

it('排序保持原快照，缺失的重置时间始终置后', () => {
  assert.deepEqual(ids(filterAndSort(items, '', { key: 'name', direction: 'asc' })), ['2', '1', '3'])
  assert.deepEqual(ids(filterAndSort(items, '', { key: 'account', direction: 'asc' })), ['2', '1', '3'])
  assert.deepEqual(ids(filterAndSort(items, '', { key: 'status', direction: 'asc' })), ['1', '2', '3'])
  assert.deepEqual(ids(filterAndSort(items, '', { key: 'reset', direction: 'asc' })), ['2', '1', '3'])
  assert.deepEqual(ids(filterAndSort(items, '', { key: 'reset', direction: 'desc' })), ['1', '2', '3'])
  assert.deepEqual(ids(items), ['3', '1', '2'])
})

it('先筛选排序再分页，空结果及删除末页后回到有效页', () => {
  const sorted = filterAndSort(items, 'key', { key: 'name', direction: 'asc' })
  assert.deepEqual(ids(paginate(sorted, 1, 2).rows), ['2', '1'])
  assert.deepEqual(ids(paginate(sorted, 2, 2).rows), ['3'])
  assert.deepEqual(paginate(sorted.slice(0, 2), 2, 2), { currentPage: 1, rows: sorted.slice(0, 2) })
  assert.deepEqual(paginate([], 8, 20), { currentPage: 1, rows: [] })
})

it('默认按创建时间倒序，同值按 ID 排序', () => {
  const rows = items.map(row => ({ ...row, created: row.id === '2' ? 300 : 100 }))
  assert.deepEqual(ids(filterAndSort(rows, '')), ['2', '1', '3'])
})
