import type { Transport } from '../../platform/types'

/** Who may apply a change to a point (ADR 0067): presentation and operational changes apply at once, clinically visible ones wait for a reviewer. */
export type PointClass = 'presentation' | 'operational' | 'clinically-visible'

/** What a point's value is. */
export type PointType = 'boolean' | 'integer' | 'code' | 'codes' | 'order'

/** A point's value: a boolean, an integer, a code, or codes. */
export type PointValue = boolean | number | string | string[]

/** The values a point allows: a range of whole numbers, or a list. */
export type Allowed = { minimum: number; maximum: number } | { values: (number | string)[] }

/** An override point a base package declares (`health_configuration::overrides::Point`). */
export interface Point {
  key: string
  type: PointType
  default: PointValue
  allowed?: Allowed
  class: PointClass
  description?: string
}

/** The scope's own setting of one point a base package active there declares. */
export interface ScopePoint {
  package: string
  version: string
  point: Point
  /** The scope's own value, if it sets one. */
  value: PointValue | null
  /** What it inherits from its district, if the district sets one. */
  inherited: PointValue | null
  /** Why the scope's value is not one the point allows now. */
  problem: string | null
}

/** One setting of an override package. */
export interface Setting {
  package: string
  key: string
  value: PointValue
}

/** One change asked for: a new value, or `null` to go back to what the scope inherits. */
export interface SettingChange {
  package: string
  key: string
  value: PointValue | null
}

/** Where an activation applies. */
export type Scope = { level: 'national' } | { level: 'district'; district: string } | { level: 'facility'; facility: string } | { level: 'program'; facility: string; program: string }

/** A scope's clinically visible changes, waiting for a reviewer (`health_configuration::overrides::Request`). */
export interface OverrideRequest {
  id: string
  scope: Scope
  package: string
  changes: SettingChange[]
  requestedBy: string
  requestedAt: string
  status: 'pending' | 'approved' | 'rejected'
  decidedBy?: string
  decidedAt?: string
  reason?: string
  published?: string
  /** The facility's or district's name, in a reviewer's list. */
  placeName?: string | null
}

/** What the Facility settings page shows of the session's facility or district. */
export interface ScopeSettings {
  scope: Scope
  place: { code: string | null; name: string | null }
  package: string | null
  version: string | null
  points: ScopePoint[]
  orphaned: { setting: Setting; problem: string }[]
  pending: OverrideRequest[]
  /** Whether the session holds configuration.override. */
  canChange: boolean
  /** Whether the session reviews clinically visible requests (metadata.review and metadata.approve at a district or central). */
  canReview: boolean
}

/** What a change of settings did. */
export interface Applied {
  /** The override version published and activated, `name@version`, if any change applied at once. */
  published: string | null
  /** The request the clinically visible changes wait in, if any. */
  request: OverrideRequest | null
  page: ScopeSettings
}

/** A request central refused: the status and its explanation. */
export class SettingsError extends Error {
  constructor(
    readonly status: number,
    readonly detail: string,
  ) {
    super(`the facility settings request failed: ${status} ${detail}`)
    this.name = 'SettingsError'
  }
}

function isObject(body: unknown): body is Record<string, unknown> {
  return typeof body === 'object' && body !== null
}

function refused(status: number, body: unknown): SettingsError {
  const detail = isObject(body) && typeof body['detail'] === 'string' ? body['detail'] : ''
  return new SettingsError(status, detail)
}

/** The query keys, under one root so a change refreshes them all. */
export const SETTINGS = 'facility-settings'

/** The session's facility or district settings (`GET /api/facility-settings`). */
export function settingsQuery(transport: Transport) {
  return {
    queryKey: [SETTINGS, 'page'],
    queryFn: async ({ signal }: { signal?: AbortSignal }): Promise<ScopeSettings> => {
      const response = await transport.request({ method: 'GET', path: '/facility-settings', ...(signal === undefined ? {} : { signal }) })
      if (response.status !== 200 || !isObject(response.body)) throw refused(response.status, response.body)
      return response.body as unknown as ScopeSettings
    },
  }
}

/** Changes the session's settings (`POST /api/facility-settings`). */
export async function changeSettings(transport: Transport, changes: SettingChange[]): Promise<Applied> {
  const response = await transport.request({ method: 'POST', path: '/facility-settings', body: { changes } })
  if (response.status !== 200 || !isObject(response.body)) throw refused(response.status, response.body)
  return response.body as unknown as Applied
}

/** The requests waiting for a reviewer in the session's area (`GET /api/facility-settings/requests`). */
export function requestsQuery(transport: Transport) {
  return {
    queryKey: [SETTINGS, 'requests'],
    queryFn: async ({ signal }: { signal?: AbortSignal }): Promise<OverrideRequest[]> => {
      const response = await transport.request({ method: 'GET', path: '/facility-settings/requests', ...(signal === undefined ? {} : { signal }) })
      if (response.status !== 200 || !isObject(response.body) || !Array.isArray(response.body['requests'])) throw refused(response.status, response.body)
      return response.body['requests'] as OverrideRequest[]
    },
  }
}

/** Approves a request, or rejects it for `reason`. */
export async function decideRequest(transport: Transport, id: string, decision: 'approve' | 'reject', reason = ''): Promise<OverrideRequest> {
  const response = await transport.request({
    method: 'POST',
    path: `/facility-settings/requests/${encodeURIComponent(id)}/${decision}`,
    body: decision === 'reject' ? { reason } : {},
  })
  if (response.status !== 200 || !isObject(response.body)) throw refused(response.status, response.body)
  return response.body as unknown as OverrideRequest
}

/** Whether two values are the same. */
export function sameValue(a: PointValue | null, b: PointValue | null): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

/** What the scope uses now: its own value, else what it inherits, else the point's default. */
export function effective(point: ScopePoint): PointValue {
  return point.value ?? point.inherited ?? point.point.default
}

/** The changes between the scope's values and `edited`, keyed `package key`. A value equal to what it inherits removes the setting. */
export function changesOf(points: ScopePoint[], edited: Record<string, PointValue | null>): SettingChange[] {
  const changes: SettingChange[] = []
  for (const point of points) {
    const id = pointId(point)
    if (!(id in edited)) continue
    const wanted = edited[id] ?? null
    const inherited = point.inherited ?? point.point.default
    const value = wanted !== null && sameValue(wanted, inherited) && point.value === null ? null : wanted
    if (!sameValue(value, point.value)) changes.push({ package: point.package, key: point.point.key, value })
  }
  return changes
}

/** A point's id on the page. */
export function pointId(point: { package: string; point: { key: string } }): string {
  return `${point.package} ${point.point.key}`
}

/** `order` moved one place: `code` up (-1) or down (+1). */
export function moved(order: string[], code: string, by: -1 | 1): string[] {
  const at = order.indexOf(code)
  const to = at + by
  if (at < 0 || to < 0 || to >= order.length) return order
  const next = [...order]
  next[at] = order[to] as string
  next[to] = code
  return next
}

/** A value, as text. */
export function valueText(value: PointValue | null): string {
  if (value === null) return ''
  if (Array.isArray(value)) return value.join(', ')
  return String(value)
}
