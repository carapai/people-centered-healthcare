import { tmpdir } from 'node:os'
import { join } from 'node:path'

/** Where the e2e backend's development outbox puts patients' one-time codes, one
 * `{phone} {code}` line each (#111; there is no SMS provider yet, #235); HEALTH_DEV_OTP_OUTBOX
 * moves it, e.g. for a second backend beside a dev one. */
export const OTP_OUTBOX = process.env['HEALTH_DEV_OTP_OUTBOX'] ?? join(tmpdir(), 'health-e2e-otp-outbox')

// The e2e users, provisioned by backend.ts at KAM013, or at the place a user names.
export const USERS = {
  clerk: { username: 'e2e-clerk', password: 'tumbling otter quarry seven', roles: 'clerk' },
  reviewer: { username: 'e2e-reviewer', password: 'patient heron basket ninety', roles: 'reviewer' },
  storekeeper: { username: 'e2e-storekeeper', password: 'copper lantern meadow forty', roles: 'storekeeper' },
  cashier: { username: 'e2e-cashier', password: 'saffron kettle harbour nine', roles: 'cashier' },
  // The till supervisor is also KAM013's facility admin, who changes its Facility settings (#833).
  supervisor: { username: 'e2e-supervisor', password: 'granite willow pocket eleven', roles: 'supervisor,facility-admin' },
  nurse: { username: 'e2e-nurse', password: 'amber falcon ladder twelve', roles: 'nurse' },
  clinician: { username: 'e2e-clinician', password: 'velvet otter compass thirty', roles: 'clinician' },
  pharmacist: { username: 'e2e-pharmacist', password: 'linen badger orchard sixty', roles: 'pharmacist' },
  labtech: { username: 'e2e-labtech', password: 'quartz heron lantern eighty', roles: 'labtech' },
  verifier: { username: 'e2e-verifier', password: 'cobalt tapir meadow ninety', roles: 'labtech' },
  studio: { username: 'e2e-studio', password: 'marble pelican ferry seventy', roles: 'studio' },
  // The Studio's other steps (#835): the seeded OPD draft's author, a second approver (a program
  // package needs two), and who publishes and activates it.
  author: { username: 'e2e-author', password: 'thistle beacon rafter forty', roles: 'author' },
  // A second author, to take a draft handed over to them (#493).
  coauthor: { username: 'e2e-coauthor', password: 'meadow falcon ribbon twenty', roles: 'author' },
  approver: { username: 'e2e-approver', password: 'juniper walrus anchor fifty', roles: 'approver' },
  publisher: { username: 'e2e-publisher', password: 'cinder otter gazebo sixty', roles: 'publisher' },
  // A role held at a district, not a facility (ADR 0094; #869): signs in for Kampala district,
  // whose area lists its facilities from the NHFR sample, and reads no patient-level records;
  // it explores the area's indicator summaries (#599), and saves and shares Dashboards
  // (analytics.author, #602).
  // It also reviews Kampala's facilities' clinically visible Facility settings (#833).
  district: { username: 'e2e-district', password: 'kestrel lagoon pillar thirteen', roles: 'district,analyst,settings-reviewer', place: 'district-kampala' },
  // Another district's user, at Wakiso, who may explore but not author: opens what Kampala shares
  // with every district and sees Wakiso's figures (#602).
  wakiso: { username: 'e2e-wakiso', password: 'harrier canyon velvet fourteen', roles: 'district', place: 'district-wakiso' },
  // A role held at the national place (`central`, ADR 0094): explores every region, and maps them
  // shaded by band over the national core's boundaries (#604). Its `access` role administers
  // places (#873): it imports the NHFR and assigns roles at any place.
  national: { username: 'e2e-national', password: 'osprey granary violet fifteen', roles: 'district,access', place: 'central' },
  // Every right, for exploring a local backend by hand; no test signs in as it.
  admin: { username: 'admin', password: 'harbour lantern meadow quartz', roles: 'admin' },
} as const

/** The admin role: every FHIR interaction on every resource type, break-glass, and every named
 * permission the platform checks. A permission added to the code belongs here too. */
export const ADMIN_PERMISSIONS = [
  '*.cruds',
  'access.administer',
  'break-glass',
  'break-glass.alerts',
  'break-glass.review',
  'analytics.author',
  'appointments.book',
  'caregiver.manage',
  'careplans.manage',
  'careplans.view',
  'configuration.activate',
  'configuration.override',
  'consultation.document',
  'encounters.checkin',
  'encounters.manage',
  'laboratory.verify',
  'laboratory.work',
  'medications.prescribe',
  'metadata.approve',
  'metadata.author',
  'metadata.manage',
  'metadata.publish',
  'metadata.review',
  'orders.request',
  'payments.cash',
  'payments.refund',
  'payments.supervise',
  'places.manage',
  'pharmacy.dispense',
  'pharmacy.view',
  'pricing.approve',
  'pricing.manage',
  'pricing.quote',
  'programs.enrol',
  'programs.manage',
  'programs.view',
  'queues.view',
  'queues.work',
  'registry.review',
  'reporting.view',
  'results.review',
  'stock.manage',
  'sync.resolve-conflicts',
  'workflow.supervise',
  'workflow.work',
]
