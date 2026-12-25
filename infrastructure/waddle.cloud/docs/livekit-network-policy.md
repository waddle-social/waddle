# LiveKit network policy

Chart 0.4.0 installs a namespaced `CiliumNetworkPolicy` named
`<release>-policy` when `networkPolicy.enabled` is true (the default).
It selects the same app and instance labels as the SFU Deployment.
Each release can use a different signaling port, RTC and TURN ports,
relay range, metrics namespace and webhook destination.

## Configure a release

- Set `networkPolicy.metricsNamespace` to the namespace that scrapes the
  configured Prometheus port. The default is `grafana-alloy`.
- For a WaddleServer in this cluster, use its Service URL, for example
  `http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook`.
  The chart allows TCP to the selected WaddleServer instance in that namespace
  on the specified port. The Service and pod ports must agree.
- For a remote server, use its HTTPS hostname. The policy uses the exact
  hostname from each `webhook.urls` entry and its port (443 by default).
  This needs Cilium's [DNS proxy](https://docs.cilium.io/en/stable/security/dns/)
  and kube-dns in `kube-system`. DNS rules allow traffic to resolved IPs.
  TLS checks the server name. Neither the path nor the HTTP method is a
  network policy boundary.
- Set `networkPolicy.storePort` only when the SFU has a store. The default
  of zero permits no store traffic. A positive value allows TCP in the
  release namespace to pods labelled `app.kubernetes.io/component=store`
  and `app.kubernetes.io/instance=<release>`. Leave it at zero for the chart's
  own store (`store.enabled`): the SFU does not use it yet, and it also needs a
  way to the sentinels (#1535). That store brings its own policy,
  `<release>-store-policy`, described in the
  [chart README](../charts/livekit-sfu/README.md#connect-to-it).
- Setting `coturn.enabled` requires `networkPolicy.enabled`. The chart adds
  a `<release>-turn` policy that selects the release's coturn pods.
  It permits TCP from the Gateway ingress and nodes to
  `coturn.tlsContainerPort`, and UDP from nodes and `world` to `coturn.udpPort`.
  The coturn and SFU policies allow UDP from coturn to this release's RTC
  UDP port and from the SFU to the release's coturn relay range. When the RTC
  NodePort is enabled, coturn can also send UDP to node identities on that
  RTC port. Coturn limits relay peers to `coturn.peerIP`. See the
  [chart README](../charts/livekit-sfu/README.md#coturn).
- Embedded TURN forwards media to the advertised RTC candidate over UDP,
  including for a client connected over TURN/TLS. When that candidate is a
  NodePort, the policy permits egress to `host` and `remote-node` only on
  this release’s RTC UDP port (30882 on the shared SFU). The TURN listener
  and relay allocation range grant no additional access to node ports.
- Clusters without Cilium and deployments using `podHostNetwork` need
  separate isolation. Install it before setting `networkPolicy.enabled=false`.
  Retain the node firewall rules for public media ports.

## Move the shared SFU without a policy gap

Production stays on chart 0.2.0 until #3645. Keep
`gitops/livekit-sfu/networkpolicy.yaml` in the Kustomization while that
version is pinned. Upgrading the chart can restart the only SFU pod.

1. In a quiet window with no active calls, upgrade the HelmRelease to 0.4.0
   or later with the policy enabled. Keep the GitOps policy in this change.
   Helm creates `livekit-sfu-policy` alongside Flux's `livekit-sfu`.
2. Wait for the HelmRelease to be ready. Check that both policies select
   the current SFU pod and that Cilium has applied the new policy on the
   node running it. Check the Cilium endpoint's realized ingress and egress
   rules and policy revision. Resource creation alone does not prove
   enforcement.

   ```sh
   kubectl -n livekit get helmrelease livekit-sfu
   kubectl -n livekit get ciliumnetworkpolicies livekit-sfu livekit-sfu-policy -o yaml
   kubectl -n livekit get pods -l app.kubernetes.io/instance=livekit-sfu -o wide --show-labels
   kubectl -n livekit get ciliumendpoints -o yaml
   ```

3. Confirm signaling, media, both TURN transports, metrics and a signed
   [webhook delivery](livekit-webhooks.md#verify). During overlap, the
   effective allow rules are the union of both policies. If any check
   fails, keep the GitOps policy and roll back the chart.
4. Only after these checks, remove the GitOps policy file and its
   Kustomization entry in a separate change. Retire the legacy comparison
   in `TestNetworkPolicyAdmitsTurnUDPFromWorld` and retain the chart check.
5. Keep the maintenance window open. Confirm Flux pruned the old policy,
   Cilium applied the new revision and the chart policy alone selects the
   SFU. Check that the realized rules permit UDP to the RTC NodePort on
   both node identities and exclude general TCP egress on port 443.
   Repeat the signaling, metrics and signed webhook checks.
6. **Test fresh calls after pruning.** Use two external clients with
   relay-only ICE. First allow only TURN/UDP, then establish a new call
   with only TURN/TLS. For each call verify the selected candidate is
   `relay` on the expected transport, audio and video arrive in both
   directions, and the SFU sees no Cilium drops to the RTC NodePort.
   A STUN binding response or an existing call cannot establish this.
   Record the UTC time, Cilium revision, selected transports and media
   results in the release log. Do not record credentials or call media.
7. If any check fails or the relay path cannot be confirmed, restore the
   GitOps policy and Kustomization entry immediately. Verify Cilium has
   reapplied it before downgrading the chart. Repeat the fresh calls
   before ending the maintenance window.
