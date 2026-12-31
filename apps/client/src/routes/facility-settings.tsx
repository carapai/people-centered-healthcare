import { createFileRoute } from '@tanstack/react-router'

import { FacilitySettingsPage } from '../features/facility-settings/FacilitySettingsPage'

export const Route = createFileRoute('/facility-settings')({
  component: FacilitySettingsPage,
})
