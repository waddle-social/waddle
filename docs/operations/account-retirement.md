# Retiring an account (#2047)

A Waddle home never issues the JID of a retired account to a new holder
(ADR-0020 D8). Grants follow JID semantics, here and on every deployment
that issued one to the address, so an address that changed holder would hand
the previous holder's grants to the new one. Retirement records the JID in a
ledger that every provisioning path reads
([design](../../server/docs/planning/host-grant-authority-2047.md#non-reuse-of-retired-account-jids-d8)).

Retirement is an operator's act and cannot be undone: no command removes a
JID from the ledger. Use it when an account is deleted for good. To reset a
password or to lock an account out, change its credentials instead.

## What retirement does

One transaction:

- records the account's bare JID, in canonical form, in
  `retired_account_jids`;
- removes the account's native credentials (`native_users`);
- removes its account row (`users`) and, with it, its identity-provider
  links and its sessions;
- removes the messages its offline store holds for its next session
  (`pending_delivery`) under the canonical JID: the account has no next
  session. From the commit on the store refuses every message for the
  account, under any spelling of its JID, whoever offers it: a sender, the
  end of one of its sessions, or the recovery of messages a session was
  holding. Such a message is discarded and its sender is not answered.

Then, in the same command, after the commit:

- every serving server ends the account's open sessions;
- the messages the offline store kept from before the retirement under
  another spelling of the JID (a domain written with U-labels, a message
  stored before recipients were prepared) are removed. Finding them reads
  every recipient of the store, which no index serves, so this runs in a
  transaction of its own that locks no account table and holds up no
  login, with a 30 s bound on each statement. It removes nothing for a JID
  the ledger does not hold, and running it again removes nothing more. A
  store too large to read within the bound fails it on every run; the
  messages then stay, undelivered, and no other account can hold the
  JID. The command records a request; each server reads it within about
a second, and from then on:

- closes every live stream of the account it hosts. The client is sent the
  stream error `<not-authorized/>` (RFC 6120 §4.9.3.12) and the stream is
  closed; the session is not kept for resumption;
- ends every stream-management session of the account that waits for the
  client to resume (XEP-0198), wherever the session's state is held. What
  such a session held for the client is discarded, not stored, and no
  later recovery delivers it;
- once it holds neither, checks that the account's offline store is
  empty;
- refuses a stream of the account that authenticated before the
  retirement and binds a resource or resumes afterwards, with the same
  `<not-authorized/>`.

Each ended session leaves as a disconnecting client does: its local
contacts receive its unavailable presence, it leaves the local rooms it
occupied (the room tells its occupants, including those on other
deployments), and it leaves the rooms it joined on other deployments.

Each server acknowledges the request with what it ended, and the command
waits for the acknowledgements.

Afterwards:

| Path | With the retired JID |
| --- | --- |
| Native registration | Refused. |
| Login through an identity provider whose derived name is the retired one | Refused with `username_retired` (HTTP 409). No account is created, under the retired JID or any other name; the same provider subject returning is refused the same way. |
| A login whose credentials were checked just before the retirement | No session and no account row is created. |
| A stream that authenticated before the retirement | Its bind or resume ends the stream with `<not-authorized/>`. |
| Fixed-account bootstrap of a test deployment | Fails at startup; configure another name. |

It does not:

- tell the account's contacts on other deployments that it went offline.
  The S2S router refuses everything a retired account sends, its final
  unavailable presence included, so a remote contact may keep showing the
  account's last presence until its own server learns otherwise. Rooms on
  other deployments are left: that leave is the router's own;
- revoke the account's grants in any room, on this deployment or another;
- remove the account's stored data (roster, archive, uploads).

## Procedure

1. **Revoke the account's grants in enrolled communities**, through the
   revocation fence, as in steps 2 to 4 of the
   [reassignment runbook](authz-host-grant-reassignment.md):

   ```sh
   waddle-server host-grant grants --subject user@example.com
   waddle-server host-grant revoke-account --subject user@example.com \
       --operation-id "$(uuidgen)" --account-domain "$WADDLE_XMPP_DOMAIN"
   ```

   An account that is a room's only owner is refused there (`last_owner`):
   have another owner granted first. Revoke its standing in rooms no scope
   enrolls through those rooms' own administration.

2. **Retire the account** through the running server, with the XEP-0133
   "Delete User" ad-hoc command (XEP-0050) as a configured admin of the
   account's tenant (its manifest `admins`, exact bare JIDs; for a default
   tenant without a manifest, `WADDLE_SERVER_ADMINS`), addressing the command
   to that tenant's domain (`to`). The admin may be an account of another
   tenant the same server hosts if the target tenant lists it (see [co-hosted
   tenant admins](../runbooks/waddle-next-cutover.md#co-hosted-tenant-admins)).
   An owner of a Space is not one. There is no offline command: Turso takes an exclusive lock on a
   tenant's database file, so a second process cannot open it while the
   server runs, and the retirement needs the servers running to end the
   account's sessions.

   Send `execute` for the node `http://jabber.org/protocol/admin#delete-user`
   to the server's domain. The server answers `status='executing'` with a
   form whose `FORM_TYPE` is `http://jabber.org/protocol/admin` and a
   required `jid-multi` field `accountjids`. Submit the form with the bare
   JIDs of up to 10 accounts of the owner's own tenant:

   ```xml
   <iq type='set' id='delete-user-2' to='example.com'>
     <command xmlns='http://jabber.org/protocol/commands'
              node='http://jabber.org/protocol/admin#delete-user'
              sessionid='...'>
       <x xmlns='jabber:x:data' type='submit'>
         <field var='FORM_TYPE'><value>http://jabber.org/protocol/admin</value></field>
         <field var='accountjids'><value>user@example.com</value></field>
       </x>
     </command>
   </iq>
   ```

   The command is discoverable through `disco#items` on the commands node.
   It answers with these errors, and retires nothing when it does:

   - `forbidden`: the requester is not a configured owner of their tenant,
     or a JID is at another domain than the requester's;
   - `not-allowed`: a JID is the requester's own account or another
     configured owner's, which this command never retires;
   - `item-not-found`: a JID is neither a local account nor an already
     retired one;
   - `bad-request`: a malformed submission or a JID with no localpart;
   - `internal-server-error`: a statement failed.

   The server answers `status='completed'` with notes:

   - an `info` note counts the accounts retired;
   - a `warn` note says that not every serving server confirmed ending the
     account's sessions within 20 s, or that no serving server holds a
     lease: the account is retired, and a server that did not confirm ends
     the sessions when it next polls (within about a second when it is
     running). Submit the form again to wait again. Each account waits for
     its own 20 s, all accounts at the same time;
   - a `warn` note says that the offline messages kept under other spellings
     of the JID were not all removed: submit the form again.

   Submitting the form again is safe: it finds the JID already retired,
   removes whatever account rows and offline messages it still finds and
   records a new request, which every serving server takes up again.

   Each serving server acknowledges the request with what it ended
   (`account_session_ending_acks`). A server that stopped renewing its lease
   is `lapsed` about 17 s after the request is first read (the lease's 15 s
   lifetime and a 2 s grace) and holds none of the account's sessions any
   more: its streams went with its process or will be ended when it serves
   again. A request that finds no serving server stays recorded, and a
   server that starts within a day ends the account's remaining detached
   sessions and refuses its bindings.

   An account of a tenant with a database of its own is retired in that
   database. The servers read requests only in the deployment database, so
   the command records the request, and the JID's ledger row, there as well
   and waits there.

   The retirement locks the two account tables for its one transaction;
   the writers of those tables that arrive meanwhile (registrations, and
   every login) wait until it ends. SQLite runs one writing transaction at a
   time. The sweep of other spellings, the request and the wait that follow
   lock no account table.

3. **Check the outcome.** The command sees only the servers that hold a
   lease, so first check that every server that serves the deployment
   runs a release with this step. A server is missing when it runs a release without this
   step, when its restricted runtime role lacks the grants the owner phase
   of this release adds, when it cannot write its lease, or when its clock
   runs well behind the command's host (see [Ending sessions](#ending-sessions)); such a server
   ends nothing, and the account's streams on it stay open until the client
   disconnects or the server restarts.

   With every serving server on such a release, a result without a `warn`
   note about sessions means that no server holds a session of the account.
   A `lapsed` server that is still running is stalled: once it serves again
   within a day it ends what it holds; restart it if it does not recover. A
   server started more than a day after the retirement holds no session of
   the account from before it started and refuses none of its bindings,
   which the removed credentials and sessions already prevent.

   The step needs every serving server on a release that has it, with the
   owner phase of that release applied first, as for any migration.

4. **Tell the other deployments** that issued grants to the JID, where that
   matters: they cannot see the retirement. A home that keeps this ledger
   never reassigns the address, so their grants stay with nobody rather than
   pass to a new holder.

## The ledger

`retired_account_jids` holds one row per retired JID: the canonical bare JID,
its canonical localpart and when it was retired. Rows are never updated or
deleted. Under the restricted runtime role the server can read the ledger and
nothing else, so a server can neither retire a JID nor make one available
again. A server whose database role cannot read the ledger refuses to start,
with an error that names `retired_account_jids`: every account provisioning,
session creation and offline-store write reads it, and the owner phase grants
the runtime role `SELECT` on it. Keep the ledger in every backup and restore it with the account
tables: a database restored to before a retirement holds the account again
and no ledger row, and the retirement has to be repeated.

## Ending sessions

Three tables, on both engines (migration 2015), carry the second step:

- `account_session_ending_replicas`: one lease per serving server process,
  registered when it starts serving, renewed every 5 s for 15 s, and ended
  when it stops;
- `account_session_ending_requests`: one row per run of the command, naming
  the retired JID;
- `account_session_ending_acks`: each server's progress on a request: when
  it took the request up, when it completed it, and what it ended.

A server acts on a request of the last day whose JID the ledger holds.
Under the restricted runtime role a server registers and renews its lease
and records its acknowledgements; it reads requests and deletes nothing.

What this costs every deployment, whether or not an account is ever
retired: each serving server process updates its one lease row every 5 s
and reads the requests once a second in a read-only transaction that
writes nothing (on PostgreSQL four statements: two statement bounds, the
select and the rollback). The lease's expiry is not indexed, so on
PostgreSQL the update is a heap-only one.

The command removes leases that ended more than a day ago and requests
older than two days, with their acknowledgements, each time it runs.

The command decides that a server serves by seeing its lease renewed while
it waits, on its own clock; which leases it looks at depends on the clocks
of the hosts, and it looks at every lease whose recorded end is no earlier
than 10 s before the request. Keep the hosts' clocks in sync (NTP): the
command does not wait for a server whose clock runs more than about 20 s
behind its own.
