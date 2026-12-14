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
  and `app.kubernetes.io/instance=<release>`. Configure the store's ingress
  for this SFU separately. The chart does not deploy a store yet.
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
   After Flux prunes the old policy, repeat the checks, including that
   the new policy still selects the SFU and no longer allows general
   TCP egress on port 443.
5. To roll back after pruning, restore the GitOps policy and Kustomization
   entry first. Verify Cilium enforcement before downgrading the chart.
