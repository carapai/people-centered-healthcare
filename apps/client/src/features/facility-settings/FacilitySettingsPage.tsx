import { css } from '@health/design-system/css'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { useIntl } from 'react-intl'

import { facilitySettingsMessages as m } from '../../i18n/messages'
import { usePlatform } from '../../platform'
import {
  type Applied,
  changeSettings,
  changesOf,
  decideRequest,
  effective,
  moved,
  type OverrideRequest,
  type PointClass,
  type PointValue,
  pointId,
  requestsQuery,
  SETTINGS,
  type ScopePoint,
  type ScopeSettings,
  SettingsError,
  settingsQuery,
  valueText,
} from './api'

const page = css({ display: 'flex', flexDirection: 'column', gap: '6', maxWidth: '3xl' })
const heading = css({ fontSize: '2xl', fontWeight: 'semibold' })
const subheading = css({ fontSize: 'lg', fontWeight: 'semibold' })
const card = css({ display: 'flex', flexDirection: 'column', gap: '2', p: '4', borderWidth: '1px', borderColor: 'border.default', borderRadius: 'md' })
const list = css({ display: 'flex', flexDirection: 'column', gap: '3' })
const row = css({ display: 'flex', flexWrap: 'wrap', gap: '2', alignItems: 'center' })
const muted = css({ color: 'fg.muted' })
const danger = css({ color: 'danger.text' })
const control = css({ minHeight: 'control', px: '2', borderWidth: '1px', borderColor: 'border.default', borderRadius: 'md', fontSize: 'control' })
const button = css({
  minHeight: 'control',
  px: 'controlX',
  bg: 'accent.default',
  color: 'accent.fg',
  borderRadius: 'md',
  fontSize: 'control',
  cursor: 'pointer',
  alignSelf: 'flex-start',
  _focusVisible: { outline: '2px solid', outlineColor: 'focusRing' },
  _disabled: { opacity: '0.5', cursor: 'not-allowed' },
})
const quiet = css({
  minHeight: 'control',
  px: 'controlX',
  borderWidth: '1px',
  borderColor: 'border.default',
  borderRadius: 'md',
  fontSize: 'control',
  cursor: 'pointer',
  _focusVisible: { outline: '2px solid', outlineColor: 'focusRing' },
  _disabled: { opacity: '0.5', cursor: 'not-allowed' },
})

const CLASSES: PointClass[] = ['presentation', 'operational', 'clinically-visible']

function reasonOf(error: unknown): string {
  if (error instanceof SettingsError) return error.detail === '' ? String(error.status) : error.detail
  return String(error)
}

/**
 * The Facility settings page at central (ADR 0067; #833): the override points the base packages
 * active at the session's facility or district declare. Someone whose role gives
 * `configuration.override` changes them; presentation and operational changes apply at once, and
 * clinically visible ones wait for a district or central reviewer, who approves or rejects them
 * here too.
 */
export function FacilitySettingsPage() {
  const intl = useIntl()
  const { transport } = usePlatform()
  const settings = useQuery(settingsQuery(transport))
  if (settings.data === undefined) {
    if (settings.isPending) return <p role="status">{intl.formatMessage(m.fsLoading)}</p>
    const forbidden = settings.error instanceof SettingsError && settings.error.status === 403
    const elsewhere = settings.error instanceof SettingsError && settings.error.status === 422
    return (
      <section className={page}>
        <h1 className={heading}>{intl.formatMessage(m.fsTitle)}</h1>
        <p role="alert" className={forbidden || elsewhere ? muted : danger}>
          {forbidden ? intl.formatMessage(m.fsForbidden) : elsewhere ? intl.formatMessage(m.fsNoLayer) : intl.formatMessage(m.fsFailed, { reason: reasonOf(settings.error) })}
        </p>
      </section>
    )
  }
  return <Settings settings={settings.data} />
}

function Settings({ settings }: { settings: ScopeSettings }) {
  const intl = useIntl()
  const { transport } = usePlatform()
  const queryClient = useQueryClient()
  const [edited, setEdited] = useState<Record<string, PointValue | null>>({})
  const changes = changesOf(settings.points, edited)
  const saving = useMutation({
    mutationFn: (): Promise<Applied> => changeSettings(transport, changes),
    onSuccess: async () => {
      setEdited({})
      await queryClient.invalidateQueries({ queryKey: [SETTINGS] })
    },
  })
  const removing = useMutation({
    mutationFn: (change: { package: string; key: string }) => changeSettings(transport, [{ ...change, value: null }]),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: [SETTINGS] }),
  })
  const edit = (point: ScopePoint, value: PointValue | null) => {
    saving.reset()
    setEdited((current) => ({ ...current, [pointId(point)]: value }))
  }
  const place = settings.place.name ?? settings.place.code ?? ''
  return (
    <section className={page}>
      <h1 className={heading}>{intl.formatMessage(m.fsTitle)}</h1>
      <p>{intl.formatMessage(settings.scope.level === 'district' ? m.fsIntroDistrict : m.fsIntro, { place })}</p>
      {settings.canChange ? null : <p className={muted}>{intl.formatMessage(m.fsReadOnly)}</p>}
      {settings.points.length === 0 ? <p>{intl.formatMessage(m.fsNoPoints)}</p> : null}
      <form
        className={list}
        onSubmit={(event) => {
          event.preventDefault()
          if (changes.length > 0) saving.mutate()
        }}
      >
        {CLASSES.map((kind) => {
          const points = settings.points.filter((p) => p.point.class === kind)
          if (points.length === 0) return null
          return (
            <fieldset key={kind} className={list}>
              <legend className={subheading}>{intl.formatMessage(kind === 'presentation' ? m.fsClass_presentation : kind === 'operational' ? m.fsClass_operational : m.fsClass_clinicallyVisible)}</legend>
              <p className={muted}>{intl.formatMessage(kind === 'clinically-visible' ? m.fsNeedsApproval : m.fsAppliesAtOnce)}</p>
              {points.map((point) => {
                const id = pointId(point)
                const current = id in edited ? edited[id] : undefined
                return <PointEditor key={id} point={point} value={current === undefined ? effective(point) : (current ?? point.inherited ?? point.point.default)} reverted={current === null} disabled={!settings.canChange} onChange={(value) => edit(point, value)} />
              })}
            </fieldset>
          )
        })}
        {settings.canChange && settings.points.length > 0 ? (
          <button type="submit" className={button} disabled={changes.length === 0 || saving.isPending}>
            {intl.formatMessage(m.fsApply, { count: changes.length })}
          </button>
        ) : null}
        {saving.isSuccess ? <Outcome applied={saving.data} /> : null}
        {saving.isError ? (
          <p role="alert" className={danger}>
            {intl.formatMessage(m.fsFailed, { reason: reasonOf(saving.error) })}
          </p>
        ) : null}
      </form>
      {settings.orphaned.length === 0 ? null : (
        <section className={list} aria-labelledby="fs-orphaned">
          <h2 id="fs-orphaned" className={subheading}>
            {intl.formatMessage(m.fsOrphaned)}
          </h2>
          {settings.orphaned.map(({ setting, problem }) => (
            <div key={`${setting.package} ${setting.key}`} className={row}>
              <span>
                {setting.key} ({setting.package}): {valueText(setting.value)}. {problem}
              </span>
              {settings.canChange ? (
                <button type="button" className={quiet} disabled={removing.isPending} onClick={() => removing.mutate(setting)}>
                  {intl.formatMessage(m.fsRemove)}
                </button>
              ) : null}
            </div>
          ))}
        </section>
      )}
      {settings.pending.length === 0 ? null : (
        <section className={list} aria-labelledby="fs-pending">
          <h2 id="fs-pending" className={subheading}>
            {intl.formatMessage(m.fsPending)}
          </h2>
          {settings.pending.map((request) => (
            <RequestCard key={request.id} request={request} review={false} />
          ))}
        </section>
      )}
      {settings.canReview ? <Reviews /> : null}
    </section>
  )
}

/** What a change of settings did, as a person reads it. */
function Outcome({ applied }: { applied: Applied }) {
  const intl = useIntl()
  return (
    <div role="status">
      {applied.published === null ? null : <p>{intl.formatMessage(m.fsApplied, { version: applied.published })}</p>}
      {applied.request === null ? null : <p>{intl.formatMessage(m.fsRequested)}</p>}
    </div>
  )
}

/** One point: its control by type, its default and what it inherits, and what is wrong with its value. */
function PointEditor({ point, value, reverted, disabled, onChange }: { point: ScopePoint; value: PointValue; reverted: boolean; disabled: boolean; onChange: (value: PointValue | null) => void }) {
  const intl = useIntl()
  const id = `fs-${pointId(point).replace(/[^a-z0-9]+/gi, '-')}`
  const label = point.point.description ?? point.point.key
  const allowed = point.point.allowed
  const options = allowed !== undefined && 'values' in allowed ? allowed.values.map(String) : []
  let input
  switch (point.point.type) {
    case 'boolean':
      input = <input id={id} type="checkbox" checked={value === true} disabled={disabled} onChange={(event) => onChange(event.target.checked)} />
      break
    case 'integer':
      input =
        allowed !== undefined && 'minimum' in allowed ? (
          <input id={id} className={control} type="number" min={allowed.minimum} max={allowed.maximum} value={String(value)} disabled={disabled} onChange={(event) => onChange(Number(event.target.value))} />
        ) : (
          <select id={id} className={control} value={String(value)} disabled={disabled} onChange={(event) => onChange(Number(event.target.value))}>
            {options.map((o) => (
              <option key={o} value={o}>
                {o}
              </option>
            ))}
          </select>
        )
      break
    case 'code':
      input = (
        <select id={id} className={control} value={String(value)} disabled={disabled} onChange={(event) => onChange(event.target.value)}>
          {options.map((o) => (
            <option key={o} value={o}>
              {o}
            </option>
          ))}
        </select>
      )
      break
    case 'codes': {
      const chosen = Array.isArray(value) ? value : []
      input = (
        <div id={id} className={row} role="group" aria-label={label}>
          {options.map((o) => (
            <label key={o} className={row}>
              <input type="checkbox" checked={chosen.includes(o)} disabled={disabled} onChange={(event) => onChange(options.filter((c) => (c === o ? event.target.checked : chosen.includes(c))))} />
              {o}
            </label>
          ))}
        </div>
      )
      break
    }
    case 'order': {
      const order = Array.isArray(value) ? value : []
      input = (
        <ol id={id} className={list} aria-label={label}>
          {order.map((code, at) => (
            <li key={code} className={row}>
              <span>{code}</span>
              <button type="button" className={quiet} disabled={disabled || at === 0} aria-label={intl.formatMessage(m.fsMoveUp, { code })} onClick={() => onChange(moved(order, code, -1))}>
                ↑
              </button>
              <button type="button" className={quiet} disabled={disabled || at === order.length - 1} aria-label={intl.formatMessage(m.fsMoveDown, { code })} onClick={() => onChange(moved(order, code, 1))}>
                ↓
              </button>
            </li>
          ))}
        </ol>
      )
      break
    }
  }
  const inherited = point.inherited ?? point.point.default
  return (
    <div className={card}>
      {point.point.type === 'order' || point.point.type === 'codes' ? (
        <span className={css({ fontWeight: 'medium' })}>{label}</span>
      ) : (
        <label htmlFor={id} className={css({ fontWeight: 'medium' })}>
          {label}
        </label>
      )}
      {point.point.description === undefined ? null : <span className={muted}>{point.point.key}</span>}
      {input}
      <p className={muted}>
        {point.inherited === null ? intl.formatMessage(m.fsDefault, { value: valueText(point.point.default) }) : intl.formatMessage(m.fsInherited, { value: valueText(point.inherited) })}
        {point.value === null || reverted ? null : ` ${intl.formatMessage(m.fsSetHere, { value: valueText(point.value) })}`}
      </p>
      {point.problem === null ? null : <p className={danger}>{intl.formatMessage(m.fsProblem, { problem: point.problem })}</p>}
      {point.value !== null && !disabled && !reverted ? (
        <button type="button" className={quiet} onClick={() => onChange(null)}>
          {intl.formatMessage(m.fsUseInherited, { value: valueText(inherited) })}
        </button>
      ) : null}
    </div>
  )
}

/** A request, with its changes; a reviewer approves or rejects it. */
function RequestCard({ request, review }: { request: OverrideRequest; review: boolean }) {
  const intl = useIntl()
  const { transport } = usePlatform()
  const queryClient = useQueryClient()
  const [reason, setReason] = useState('')
  const deciding = useMutation({
    mutationFn: (decision: 'approve' | 'reject') => decideRequest(transport, request.id, decision, reason),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: [SETTINGS] }),
  })
  const where = request.placeName ?? (request.scope.level === 'district' ? request.scope.district : request.scope.level === 'facility' ? request.scope.facility : '')
  return (
    <div className={card}>
      <p>{intl.formatMessage(review ? m.fsRequestFrom : m.fsRequestBy, { who: request.requestedBy, place: where, at: new Date(request.requestedAt).toLocaleString() })}</p>
      <ul className={css({ listStyle: 'disc', ps: '6' })}>
        {request.changes.map((change) => (
          <li key={`${change.package} ${change.key}`}>{change.value === null ? intl.formatMessage(m.fsChangeRemoved, { key: change.key }) : intl.formatMessage(m.fsChangeTo, { key: change.key, value: valueText(change.value) })}</li>
        ))}
      </ul>
      {review ? (
        <>
          <label className={row}>
            {intl.formatMessage(m.fsReason)}
            <input className={control} value={reason} onChange={(event) => setReason(event.target.value)} />
          </label>
          <div className={row}>
            <button type="button" className={button} disabled={deciding.isPending} onClick={() => deciding.mutate('approve')}>
              {intl.formatMessage(m.fsApprove)}
            </button>
            <button type="button" className={quiet} disabled={deciding.isPending || reason.trim() === ''} onClick={() => deciding.mutate('reject')}>
              {intl.formatMessage(m.fsReject)}
            </button>
          </div>
          {deciding.isError ? (
            <p role="alert" className={danger}>
              {intl.formatMessage(m.fsFailed, { reason: reasonOf(deciding.error) })}
            </p>
          ) : null}
        </>
      ) : (
        <p className={muted}>{intl.formatMessage(m.fsWaiting)}</p>
      )}
    </div>
  )
}

/** The requests waiting for this reviewer, across their area. */
function Reviews() {
  const intl = useIntl()
  const { transport } = usePlatform()
  const requests = useQuery(requestsQuery(transport))
  return (
    <section className={list} aria-labelledby="fs-reviews">
      <h2 id="fs-reviews" className={subheading}>
        {intl.formatMessage(m.fsReviews)}
      </h2>
      {requests.isPending ? <p role="status">{intl.formatMessage(m.fsLoading)}</p> : null}
      {requests.isError ? (
        <p role="alert" className={danger}>
          {intl.formatMessage(m.fsFailed, { reason: reasonOf(requests.error) })}
        </p>
      ) : null}
      {requests.data?.length === 0 ? <p>{intl.formatMessage(m.fsNoReviews)}</p> : null}
      {requests.data?.map((request) => (
        <RequestCard key={request.id} request={request} review />
      ))}
    </section>
  )
}
