# Facility settings

The *Facility settings* page at central (ADR 0067; configuration.md § Overrides; #833), linked from the home page at central. It is not part of the Studio. An offline facility waits: its edge receives the published override through configuration sync.

- **`FacilitySettingsPage`** (`/facility-settings`), for the session's facility, or its district for a district session:
  - Every override point the base packages active there declare, grouped by class (presentation, operations, care patients receive), each with a control for its type (a checkbox, a number or a list, codes, or an order moved up and down), the package default or the district's setting it inherits, and the value set here. *Stop setting it here* goes back to what it inherits.
  - Someone whose role gives `configuration.override` applies the changes: presentation and operational ones are published and activated at once (*Applied as …*); clinically visible ones wait, listed under *Waiting for approval*.
  - A value a newer base package no longer allows is flagged on its point, and a setting whose point is gone is listed with *Remove*.
  - A reviewer holding `metadata.review` and `metadata.approve` at a district or central sees *Requests to review*, the pending requests of the places in their area, and approves or rejects each (rejecting needs a reason). Whoever asked may not decide.
  - Without either permission the page says so quietly; a region or national session has no settings of its own.
  - On the server: `GET` and `POST /api/facility-settings`, `GET /api/facility-settings/requests` and `POST /api/facility-settings/requests/{id}/approve` or `/reject` (central-server's `settings`).
- **`api.ts`** holds the queries, the calls and the editing helpers.

## Tests

- `test/facility-settings.test.ts`: the API calls, refusals, and the editing helpers.
- `e2e/facility-settings.spec.ts`: KAM013's facility admin reorders the OPD worklist columns, which apply at once, and asks for tracing after 21 days, which Kampala's district reviewer approves; a clerk is refused.
