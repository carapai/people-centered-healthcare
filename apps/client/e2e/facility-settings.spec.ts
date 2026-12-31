import { expect, test } from '@playwright/test'

import { newPage, noViolations, press, signIn } from './helpers'
import { USERS } from './users'

// #833 (ADR 0067): the Facility settings page at central, over the sample override points the
// backend publishes and activates nationally (e2e/fixtures/settings). KAM013's facility admin
// (e2e-supervisor, whose facility-admin role gives configuration.override) applies a
// presentation change at once and asks for a clinically visible one, which Kampala's district
// reviewer (e2e-district, settings-reviewer) approves.

test('without configuration.override the page is refused', async ({ page }) => {
  await signIn(page, USERS.clerk)
  await press(page, 'Facility settings', 'link')
  await expect(page.getByRole('alert')).toHaveText('Your role does not include changing facility settings.')
})

test('a presentation change applies at once, a clinically visible one waits for the district reviewer', async ({ page, browser }) => {
  await signIn(page, USERS.supervisor)
  await press(page, 'Facility settings', 'link')
  await expect(page.getByRole('heading', { name: 'Facility settings' })).toBeVisible()
  await expect(page.getByText(/What Kisenyi HC IV may adjust/)).toBeVisible()
  await noViolations(page)

  // Presentation: the OPD worklist shows how long each patient has waited first.
  const columns = page.getByRole('list', { name: 'OPD worklist columns' })
  await press(page, 'Move waiting up')
  await press(page, 'Move waiting up')
  await expect(columns.getByRole('listitem').first()).toContainText('waiting')
  await press(page, 'Apply 1 change')
  await expect(page.getByRole('status').filter({ hasText: 'Applied as' })).toHaveText(/Applied as ug\.facility\.kam013@\d+\.\d+\.\d+\./)
  await expect(page.getByText('Set here: waiting, name, age.')).toBeVisible()

  // Clinically visible: tracing after 21 days, not 14, waits for a reviewer.
  await page.getByLabel('Days after a missed visit before tracing starts').fill('21')
  await press(page, 'Apply 1 change')
  await expect(page.getByRole('status').filter({ hasText: 'Sent for approval' })).toBeVisible()
  const pending = page.getByRole('region', { name: 'Waiting for approval' })
  await expect(pending).toContainText('tracing.missed-visit-days to 21')
  await expect(page.getByText('Set here: 21.')).toHaveCount(0)

  // Kampala's district reviewer approves it.
  const reviewer = await newPage(browser)
  await signIn(reviewer, USERS.district)
  await press(reviewer, 'Facility settings', 'link')
  const queue = reviewer.getByRole('region', { name: 'Requests to review' })
  const request = queue.getByText('Kisenyi HC IV: asked for by').locator('..')
  await expect(request).toContainText('tracing.missed-visit-days to 21')
  await noViolations(reviewer)
  await request.getByRole('button', { name: 'Approve' }).click()
  await expect(queue.getByText('Kisenyi HC IV: asked for by')).toHaveCount(0)

  // Now it applies at KAM013, once the admin opens the page again (a reload would sign them out).
  await page.goBack()
  await press(page, 'Facility settings', 'link')
  await expect(page.getByText('Set here: 21.')).toBeVisible()
  await expect(page.getByRole('region', { name: 'Waiting for approval' })).toHaveCount(0)
})
