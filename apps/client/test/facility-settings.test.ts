import { describe, expect, test } from 'vitest'

import { type ScopePoint, SettingsError, changeSettings, changesOf, decideRequest, effective, moved, requestsQuery, settingsQuery, valueText } from '../src/features/facility-settings/api'
import { fakeTransport } from './fake'

const columns = (value: string[] | null, inherited: string[] | null = null): ScopePoint => ({
  package: 'ug.moh.anc',
  version: '2.0.0',
  point: { key: 'worklist.columns', type: 'order', default: ['name', 'age', 'waiting'], allowed: { values: ['name', 'age', 'waiting'] }, class: 'presentation' },
  value,
  inherited,
  problem: null,
})

const tracing = (value: number | null): ScopePoint => ({
  package: 'ug.moh.anc',
  version: '2.0.0',
  point: { key: 'tracing.missed-visit-days', type: 'integer', default: 14, allowed: { minimum: 14, maximum: 28 }, class: 'clinically-visible' },
  value,
  inherited: null,
  problem: null,
})

describe('the Facility settings API', () => {
  test('the page is read and changes are sent', async () => {
    const page = { scope: { level: 'facility', facility: 'KAM013' }, points: [], orphaned: [], pending: [] }
    const transport = fakeTransport((request) => ({ body: request.method === 'GET' ? page : { published: 'ug.facility.kam013@1.0.0', request: null, page } }))
    expect(await settingsQuery(transport).queryFn({})).toEqual(page)
    const changes = [{ package: 'ug.moh.anc', key: 'worklist.columns', value: ['age', 'name', 'waiting'] }]
    expect((await changeSettings(transport, changes)).published).toBe('ug.facility.kam013@1.0.0')
    expect(transport.sent.map((r) => [r.method, r.path, r.body])).toEqual([
      ['GET', '/facility-settings', undefined],
      ['POST', '/facility-settings', { changes }],
    ])
  })

  test('a refusal carries its status and explanation', async () => {
    const transport = fakeTransport(() => ({ status: 403, body: { detail: 'changing facility settings needs the configuration.override permission' } }))
    await expect(changeSettings(transport, [])).rejects.toEqual(new SettingsError(403, 'changing facility settings needs the configuration.override permission'))
  })

  test('a reviewer lists requests, approves one and rejects one with a reason', async () => {
    const request = { id: 'r1', status: 'pending' }
    const transport = fakeTransport((sent) => ({ body: sent.method === 'GET' ? { requests: [request] } : request }))
    expect(await requestsQuery(transport).queryFn({})).toEqual([request])
    await decideRequest(transport, 'r1', 'approve')
    await decideRequest(transport, 'r1', 'reject', 'Tracing at 28 days misses defaulters')
    expect(transport.sent.slice(1).map((r) => [r.method, r.path, r.body])).toEqual([
      ['POST', '/facility-settings/requests/r1/approve', {}],
      ['POST', '/facility-settings/requests/r1/reject', { reason: 'Tracing at 28 days misses defaulters' }],
    ])
  })
})

describe('editing points', () => {
  test('what a scope uses is its own value, else what it inherits, else the default', () => {
    expect(effective(columns(['age', 'name', 'waiting']))).toEqual(['age', 'name', 'waiting'])
    expect(effective(columns(null, ['waiting', 'name', 'age']))).toEqual(['waiting', 'name', 'age'])
    expect(effective(columns(null))).toEqual(['name', 'age', 'waiting'])
  })

  test('only edited values that differ become changes, and removing one sends null', () => {
    const points = [columns(['age', 'name', 'waiting']), tracing(null)]
    expect(changesOf(points, {})).toEqual([])
    // Back to the order it already has: nothing to send.
    expect(changesOf(points, { 'ug.moh.anc worklist.columns': ['age', 'name', 'waiting'] })).toEqual([])
    expect(changesOf(points, { 'ug.moh.anc worklist.columns': null, 'ug.moh.anc tracing.missed-visit-days': 21 })).toEqual([
      { package: 'ug.moh.anc', key: 'worklist.columns', value: null },
      { package: 'ug.moh.anc', key: 'tracing.missed-visit-days', value: 21 },
    ])
    // Editing an unset point back to its default sets nothing.
    expect(changesOf(points, { 'ug.moh.anc tracing.missed-visit-days': 14 })).toEqual([])
  })

  test('an order moves one place at a time, and never past its ends', () => {
    expect(moved(['name', 'age', 'waiting'], 'waiting', -1)).toEqual(['name', 'waiting', 'age'])
    expect(moved(['name', 'age', 'waiting'], 'name', -1)).toEqual(['name', 'age', 'waiting'])
    expect(moved(['name', 'age', 'waiting'], 'waiting', 1)).toEqual(['name', 'age', 'waiting'])
    expect(valueText(['a', 'b'])).toBe('a, b')
    expect(valueText(true)).toBe('true')
  })
})
