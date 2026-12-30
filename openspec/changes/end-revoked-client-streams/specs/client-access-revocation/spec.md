## ADDED Requirements

### Requirement: Revoking a grant ends its open streams
When an account owner revokes a client's grant (XEP-0494 `<revoke/>`), the server SHALL end every live stream that authenticated with that grant's session, on every replica, with a `<not-authorized/>` stream error.

#### Scenario: Revoked client has a live stream
- **WHEN** the owner revokes a grant while that client has an open, bound stream
- **THEN** the stream receives `<not-authorized/>` and is closed within 5 seconds of the revoke being acknowledged
- **AND** the stream's departure is broadcast as for any closed stream

#### Scenario: Stream is on another replica
- **WHEN** the revoked client's stream is held by a different replica than the one that handled the revoke
- **THEN** that replica ends it within 5 seconds

### Requirement: Revocation is scoped to the revoked session
Revoking a grant SHALL NOT end any stream that authenticated with a different session.

#### Scenario: Owner and other clients stay connected
- **WHEN** a grant is revoked while the owner has a password-authenticated stream and another grant has a stream
- **THEN** both streams remain open

### Requirement: Waiting sessions of a revoked grant are ended
A stream-management session that belongs to the revoked session and awaits a resume SHALL be ended, and a resume of it SHALL be refused.

#### Scenario: Resume after revoke
- **WHEN** a client whose grant was revoked tries to resume its detached stream
- **THEN** the server refuses the resume with `<not-authorized/>`

### Requirement: Revocation survives a replica that was not running
A replica that starts after a revoke SHALL end the revoked session's leftovers if the revoke is within the request window.

#### Scenario: Replica restarts after revoke
- **WHEN** a replica starts within 24 hours of a revoke and holds a detached session of the revoked grant
- **THEN** it ends that session on its first poll

### Requirement: Revocation uses no per-tenant infrastructure
Ending revoked streams SHALL use the replicas' existing poll of the account database ledger, and SHALL NOT add per-tenant processes, pods, or a store outside the tenant's database.

#### Scenario: No revoke pending
- **WHEN** no revoke is pending
- **THEN** the replica's per-poll work is unchanged
