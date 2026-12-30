## ADDED Requirements

### Requirement: Revoking a grant ends its open streams
When an account owner revokes a client's grant (XEP-0494 `<revoke/>`), the server SHALL end every live stream that authenticated with that grant's login, on every replica, with a `<not-authorized/>` stream error.

#### Scenario: Revoked client has a live stream
- **WHEN** the owner revokes a grant while that client has an open, bound stream
- **THEN** the stream receives `<not-authorized/>` and is closed, normally within 5 seconds of the revoke being acknowledged
- **AND** the stream's departure is broadcast as for any closed stream

#### Scenario: Stream is on another replica
- **WHEN** the revoked client's stream is held by a different replica than the one that handled the revoke
- **THEN** that replica ends it on its next poll

### Requirement: Revocation is scoped to the revoked login
Revoking a grant SHALL NOT end any stream or detached session of a different login, SHALL NOT discard the account's offline messages, and SHALL NOT mark the account retired.

#### Scenario: Owner and other clients stay connected
- **WHEN** a grant is revoked while the owner has a password-authenticated stream, another grant has a stream, and the owner's session is bound to the same resource name
- **THEN** all of those remain open
- **AND** the owner's offline messages are unchanged

### Requirement: Waiting sessions of a revoked grant are ended
A stream-management session that belongs to the revoked login and awaits a resume SHALL be ended, and a resume of it SHALL be answered with `<failed/>`, never `<resumed/>`.

#### Scenario: Resume after revoke
- **WHEN** a stream that authenticated before the revoke detached and then tries to resume after the revoke
- **THEN** the server answers `<failed/>`

### Requirement: A stream cannot outlive a revoke by binding late
A stream that authenticated before the revoke SHALL NOT be able to bind or resume after the revoke was taken up by the replica.

#### Scenario: Bind racing the revoke
- **WHEN** a stream authenticated before the revoke binds after the replica completed the request
- **THEN** the bind is refused or the stream is closed by the next sweep

### Requirement: Revocation is atomic
The revoke SHALL delete the session and the grant and record the request in one transaction, so a revoke that succeeds always has a request recorded.

#### Scenario: Recording the request fails
- **WHEN** recording the request fails
- **THEN** the grant and its session remain, and the owner's revoke returns an error

### Requirement: Revocation survives a replica that was not running
A replica that starts after a revoke SHALL end the revoked login's leftovers if the revoke is within the request window.

#### Scenario: Replica restarts after revoke
- **WHEN** every replica was stopped during a revoke, and a replica then starts within 24 hours holding a detached session of the revoked login
- **THEN** it ends that session on its first poll

### Requirement: Revocation uses no per-tenant infrastructure
Ending revoked streams SHALL use the replicas' existing poll of the account database ledger, and SHALL NOT add per-tenant processes, pods, or a store outside the tenant's database.

#### Scenario: No revoke pending
- **WHEN** no revoke is pending
- **THEN** the replica's per-poll work is unchanged
