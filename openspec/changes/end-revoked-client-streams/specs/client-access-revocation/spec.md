## ADDED Requirements

### Requirement: Ending a grant's session ends its open streams
When the session row of an OAuth grant is deleted by a revoke (XEP-0494 `<revoke/>`), by logout with that grant's access token, or by expiry, the server SHALL end every bound stream that authenticated with that login, on every replica that holds one, with a `<not-authorized/>` stream error, and terminate (not detach) the stream-management session.

#### Scenario: Revoked client has a bound stream
- **WHEN** the owner revokes a grant while that client has a bound stream
- **THEN** the stream receives `<not-authorized/>` and is closed on the holding replica's next pass
- **AND** its resources are left as for a terminated session (unavailable presence, room departure)

#### Scenario: Stream is on another replica
- **WHEN** the stream is held by a replica other than the one that handled the delete
- **THEN** that replica ends it on its next pass

#### Scenario: Logout with an access token
- **WHEN** `POST /api/auth/logout` deletes a grant's session
- **THEN** the grant's streams are ended and the grant is not left unrevocable

#### Scenario: Expiry
- **WHEN** the janitor deletes an expired grant session
- **THEN** its streams are ended

### Requirement: Revocation is scoped to the revoked login
Ending a grant's session SHALL NOT end any stream or detached session of a different login, SHALL NOT discard the account's offline messages, SHALL NOT mark the account retired, and SHALL NOT touch sessions without a grant (including SCRAM logins).

#### Scenario: Owner and other clients stay connected
- **WHEN** a grant is revoked while the owner has a password stream bound to the same resource name, and another grant has a stream
- **THEN** both remain open and the owner's offline messages are unchanged

### Requirement: Waiting sessions of a revoked login are ended without loss
A detached stream-management session of the revoked login SHALL be ended, and the unacknowledged stanzas of it and of any terminated bound stream SHALL be treated as stanzas to an unavailable resource (promoted to offline storage or another resource, or errored); unavailable presence SHALL be broadcast and rooms left. A resume of it SHALL be answered with `<failed/>`, never `<resumed/>`.

#### Scenario: Resume after revoke
- **WHEN** a second stream that authenticated before the revoke tries to resume the first stream's previd after the revoke
- **THEN** the server answers `<failed/>`

### Requirement: A stream cannot outlive the revoke by binding late
A stream that authenticated with a grant before that grant's session row was deleted SHALL NOT keep a binding after it, however long it waited before binding. A bind refused at the first check SHALL NOT displace another login's stream or discard offline messages.

#### Scenario: Late bind
- **WHEN** such a stream binds after the delete, including on the owner's resource name (resource-bind IQ) 
- **THEN** it receives a `<not-authorized/>` stream error and is closed
- **AND** the owner's stream and offline messages are untouched

#### Scenario: Principal cannot be read
- **WHEN** the principal cannot be read at bind
- **THEN** the stream receives `<internal-server-error/>` and is closed

#### Scenario: Password login
- **WHEN** a SCRAM login whose session row failed to persist binds
- **THEN** the bind succeeds

### Requirement: A revoked login cannot resume
A stream authenticated with a revoked grant SHALL NOT receive `<resumed/>` for any session, including another login's, and a resume that completed before the revoke SHALL be ended after it.

#### Scenario: Resume completes before the revoke
- **WHEN** a resume completes and the revoke lands before the pass reads detached sessions
- **THEN** the resumed stream is ended

#### Scenario: Revoked stream resumes another login's session
- **WHEN** the stream tries to resume a previd stored under a live login
- **THEN** the server answers `<failed/>`
- **AND** that login's live stream is not detached and its stored session is unchanged, except when the revoke itself lands inside the resume (the stored session is still unchanged and resumable)

### Requirement: Deleting a grant session is atomic with its request
The delete and the request SHALL be written in one atomic write, so a delete that succeeds always has a request recorded.

#### Scenario: Recording the request fails
- **WHEN** recording the request fails
- **THEN** the session and grant remain and the operation reports failure (logout does not return success)

### Requirement: A crash does not lose a revoke
A replica that starts after a crash between the commit and the poll SHALL end the revoked login's streams and detached sessions if the request is within the request window.

#### Scenario: Crash after commit
- **WHEN** the process stops after the commit and restarts within 24 hours
- **THEN** the restarted replica ends the leftovers on its first pass

### Requirement: One tenant cannot delay another
A request that cannot be completed, a stream that does not close, or a bulk expiry in one tenant's database SHALL NOT prevent the pass from handling other tenants' requests, and SHALL NOT delay a retirement request.

#### Scenario: Failing acknowledgement
- **WHEN** one tenant's acknowledgement write fails
- **THEN** requests of other tenants are still handled in the same pass

### Requirement: No per-tenant infrastructure and no identifying telemetry
Ending streams SHALL use the replicas' existing poll of the tenant database ledger and SHALL NOT add per-tenant processes, pods or a store outside the tenant's database. The new logs and metrics SHALL carry no JID, tenant or auth context.

#### Scenario: Idle
- **WHEN** nothing is pending
- **THEN** a poll reads only the indexed request selects and writes nothing
