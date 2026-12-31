-- Facility settings' pending requests at central (#833; ADR 0067; configuration.md § Overrides):
-- a facility's or district's clinically visible override changes, waiting for a district or
-- central reviewer. Each is kept as JSON text (`health_configuration::overrides::Request`) with
-- its scope, status and when it was asked for, which the lists read. Only central keeps them.
DEFINE TABLE override_request SCHEMAFULL;
DEFINE FIELD scope ON override_request TYPE string;
DEFINE FIELD status ON override_request TYPE string;
DEFINE FIELD requested_at ON override_request TYPE datetime;
DEFINE FIELD data ON override_request TYPE string;
DEFINE INDEX override_request_status ON override_request FIELDS status;
