# Tenant Turso Cutover Runbook

Moves a deployment from the single `control.db` (SQLite) to one Turso file per
tenant (ADR-0022). The data move is `waddle-server migrate-control-db`; it
runs offline, once, before the first boot on tenant files. Every migrated
tenant file leaves the run already enrolled in lineage, so no
`WADDLE_DB_LINEAGE_ACTION` is needed afterwards.

> Status of the storage switch: ADR-0022 names `WADDLE_STORAGE=tenant-turso`
> as the switch (PR 5). Until that PR lands, no server code reads this
> variable. Steps 5 and 6 describe the intended order; confirm the switch
> exists in the image you deploy before relying on them.

## Preconditions

- `WADDLE_DEPLOYMENT_UUID` of the deployment (stable, never changes). The
  migration takes the same value as `--deployment-uuid` and refuses anything
  that is not a UUID.
- The list of tenants (each tenant id is its account domain), the default
  tenant, and any non-default MUC/Spaces domains or extra domain aliases.

## Steps

1. **Stop the server.** The migration refuses a `control.db` that holds an
   unexpired serving lease (`--assume-server-stopped` skips that check; use it
   only when the server is certainly down), and refuses any tenant file a
   process holds open (Linux, found through `/proc`; run the migration where
   the server ran).
2. **Back up and check headroom.** Copy `control.db` (with its `-wal`/`-shm`
   files, or after the server's clean shutdown) somewhere off the volume. The
   data directory (default `/var/lib/waddle/tenants`) receives one `<tenant>.db`
   per tenant plus a `template.db`; every broadcast table is written to each
   tenant, so budget about the size of `control.db` plus a copy of the
   deployment-wide rows per tenant.
3. **Dry run.** Same flags as step 4 plus `--dry-run`. It places and counts
   every row and writes nothing; rows no rule places fail the run (or use
   `--unattributed-tenant <ID>` after reading the report).
4. **Run the migration.**

   ```sh
   waddle-server migrate-control-db \
     --control-db /var/lib/waddle/control.db \
     --data-dir /var/lib/waddle/tenants \
     --tenant a.example --tenant b.example \
     --default-tenant a.example \
     --deployment-uuid "$WADDLE_DEPLOYMENT_UUID"
   ```

   Optional: `--muc-domain`, `--spaces-domain`, `--domain DOMAIN=TENANT`,
   `--unattributed-tenant`. A tenant file that already holds data is refused;
   `--force-empty-check` moves it aside as `<file>.replaced-<time>` (never
   deleted) and migrates into a fresh file.

   Inside the run, each tenant file is created from the baseline template
   (a `template.db` left by an older release is still used: files provisioned
   from it migrate forward to the current tenant schema version when opened,
   see ADR-0022 "Tenant schema versions"),
   enrolled in lineage under the deployment UUID, then filled in one write
   transaction. Commits happen only after every destination table was counted
   against what was written. After the commits every file is reopened and
   checked with the same tenant lineage verification the server uses; any
   failure fails the run.
5. **Review the report** (JSON on stdout). Check `tables[].source_rows`
   against `per_tenant` row counts, that `unattributed` is 0, and that
   `lineage` holds one UUID per tenant. Keep the report.
6. **Deploy the new image** with `WADDLE_STORAGE=tenant-turso` and
   `WADDLE_TURSO_DATA_DIR` pointing at the data directory of step 4. Do not set
   `WADDLE_DB_LINEAGE_ACTION`; `WADDLE_DEPLOYMENT_UUID` stays as it was.
7. **Verify.** Readiness returns 200 with lineage attested (see
   `db-lineage.md`), and each tenant's lineage matches the UUID in the report.
8. **Keep `control.db`** (and the step 2 backup) until the deployment has been
   verified in service.

## No rollback

Once a tenant file takes writes, `control.db` is stale for that tenant and
there is no way back to it. Roll back only before step 6, by discarding the
tenant files and restarting the old image on `control.db`.

## Failure handling

- A failed run before commit rolls every tenant back and removes the files it
  created; nothing needs cleaning up.
- If a commit fails part way, the error names the tenants already committed;
  those files are complete, the rest were rolled back. Run again with
  `--force-empty-check`.
- A lineage verification failure after commit means a tenant file is not
  attested under the given deployment UUID; do not start the server on it.
  Re-run with `--force-empty-check` and the correct `--deployment-uuid`.
