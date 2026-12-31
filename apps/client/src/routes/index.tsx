import { css } from '@health/design-system/css'
import { useQuery } from '@tanstack/react-query'
import { Link, createFileRoute } from '@tanstack/react-router'
import { useIntl } from 'react-intl'

import { accessMessages, areaMessages, explorerMessages, conflictMessages, consultationMessages, edgeStatusMessages, enrollmentMessages, facilitySettingsMessages, formMessages, inboxMessages, labMessages, messages, pharmacyMessages, placesMessages, receptionMessages, studioMessages, triageMessages, worklistMessages } from '../i18n/messages'
import { SetPin } from '../features/lock/LockGuard'
import { usePlatform } from '../platform'

export const Route = createFileRoute('/')({
  component: Home,
})

const button = css({
  alignSelf: 'flex-start',
  minHeight: 'control',
  px: 'controlX',
  bg: 'accent.default',
  color: 'accent.fg',
  borderRadius: 'md',
  fontSize: 'control',
  cursor: 'pointer',
  _focusVisible: { outline: '2px solid', outlineColor: 'focusRing' },
})

function Home() {
  const intl = useIntl()
  const platform = usePlatform()
  // `/session` is an authorized route: it answers only with a valid access token.
  const session = useQuery({
    queryKey: ['session'],
    queryFn: ({ signal }) => platform.transport.request({ method: 'GET', path: '/session', signal }),
    enabled: platform.session.accessToken() !== undefined,
  })
  const signedIn = session.data?.status === 200
  return (
    <section className={css({ display: 'flex', flexDirection: 'column', gap: '4' })}>
      <h1 className={css({ fontSize: '2xl', fontWeight: 'semibold' })}>{intl.formatMessage(messages.appName)}</h1>
      {/* The edge's own status needs no sign-in yet: the edge serves it to the node itself only. */}
      {platform.capabilities.edgeStatus ? <Link to="/edge/status">{intl.formatMessage(edgeStatusMessages.esTitle)}</Link> : null}
      {/* On an edge, each device must be enrolled before it may use the API (ADR 0009). */}
      {platform.device === undefined ? null : <Link to="/enroll">{intl.formatMessage(enrollmentMessages.enTitle)}</Link>}
      {platform.signIn === undefined ? null : signedIn ? (
        <>
          <p role="status">{intl.formatMessage(messages.signedIn)}</p>
          <nav aria-label={intl.formatMessage(messages.appName)}>
            <ul className={css({ display: 'flex', flexDirection: 'column', gap: '2' })}>
              <li>
                <Link to="/registration">{intl.formatMessage(messages.regTitle)}</Link>
              </li>
              <li>
                <Link to="/registry/reviews">{intl.formatMessage(messages.rrTitle)}</Link>
              </li>
              <li>
                <Link to="/sync/conflicts">{intl.formatMessage(conflictMessages.cfTitle)}</Link>
              </li>
              <li>
                <Link to="/break-glass/alerts">{intl.formatMessage(messages.bgAlertsTitle)}</Link>
              </li>
              <li>
                <Link to="/break-glass/reviews">{intl.formatMessage(messages.bgReviewsTitle)}</Link>
              </li>
              <li>
                <Link to="/stock">{intl.formatMessage(messages.stTitle)}</Link>
              </li>
              <li>
                <Link to="/till">{intl.formatMessage(messages.tlTitle)}</Link>
              </li>
              <li>
                <Link to="/worklists">{intl.formatMessage(worklistMessages.wlTitle)}</Link>
              </li>
              <li>
                <Link to="/forms">{intl.formatMessage(formMessages.fmTitle)}</Link>
              </li>
              <li>
                <Link to="/reception">{intl.formatMessage(receptionMessages.rcTitle)}</Link>
              </li>
              <li>
                <Link to="/reception/queues">{intl.formatMessage(receptionMessages.rcQueuesTitle)}</Link>
              </li>
              <li>
                <Link to="/triage">{intl.formatMessage(triageMessages.trTitle)}</Link>
              </li>
              <li>
                <Link to="/consultation">{intl.formatMessage(consultationMessages.csTitle)}</Link>
              </li>
              <li>
                <Link to="/pharmacy">{intl.formatMessage(pharmacyMessages.phTitle)}</Link>
              </li>
              <li>
                <Link to="/laboratory">{intl.formatMessage(labMessages.lbTitle)}</Link>
              </li>
              <li>
                <Link to="/results">{intl.formatMessage(labMessages.rsTitle)}</Link>
              </li>
              <li>
                <Link to="/inbox">{intl.formatMessage(inboxMessages.ibTitle)}</Link>
              </li>
              {/* The data explorer (ADR 0075): at central over the area's facilities, on an edge over its own. */}
              <li>
                <Link to="/explore">{intl.formatMessage(explorerMessages.exTitle)}</Link>
              </li>
              {/* Dashboards (ADR 0075): saved ones are kept at central (#602); an edge lists the standard ones, offline (#879). */}
              <li>
                <Link to="/dashboards">{intl.formatMessage(explorerMessages.dbTitle)}</Link>
              </li>
              {/* Reports (ADR 0070): run at central for the area's places, on an edge for its facility, offline (#557). */}
              <li>
                <Link to="/reports">{intl.formatMessage(explorerMessages.rpTitle)}</Link>
              </li>
              {/* Places and areas are central's (ADR 0094): the session's place and its facilities. */}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/area">{intl.formatMessage(areaMessages.arTitle)}</Link>
                </li>
              ) : null}
              {/* Administering places (#873): roles at a place, and the NHFR import. Each answers 403 to someone whose role does not include it. */}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/places/roles">{intl.formatMessage(placesMessages.plRolesTitle)}</Link>
                </li>
              ) : null}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/places/import">{intl.formatMessage(placesMessages.plImportTitle)}</Link>
                </li>
              ) : null}
              {/* Each facility's HMIS org unit ID and forms reported through the platform (#560; ADR 0069), set at central. */}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/places/reporting">{intl.formatMessage(placesMessages.plReportingTitle)}</Link>
                </li>
              ) : null}
              {/* Facility settings (ADR 0067; #833): a facility's or district's override points, set at central only, not in the Studio. */}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/facility-settings">{intl.formatMessage(facilitySettingsMessages.fsTitle)}</Link>
                </li>
              ) : null}
              {/* The Studio is central's only (studio.md § Scope). */}
              {platform.capabilities.studio ? (
                <li>
                  <Link to="/studio">{intl.formatMessage(studioMessages.sdTitle)}</Link>
                </li>
              ) : null}
              {/* Offline administration lives on the edge (offline-auth.md); it answers non-admins 403. */}
              {platform.device === undefined ? null : (
                <li>
                  <Link to="/access">{intl.formatMessage(accessMessages.acTitle)}</Link>
                </li>
              )}
            </ul>
          </nav>
          <SetPin />
          <button type="button" className={button} onClick={() => void platform.signIn?.signOut().then(() => session.refetch())}>
            {intl.formatMessage(messages.signOut)}
          </button>
        </>
      ) : (
        <button type="button" className={button} onClick={() => void platform.signIn?.start('/')}>
          {intl.formatMessage(messages.signInStart)}
        </button>
      )}
    </section>
  )
}
