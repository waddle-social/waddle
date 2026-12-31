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
  this release’s RTC UDP port. The TURN listener
  and relay allocation range grant no additional access to node ports.
- Clusters without Cilium and deployments using `podHostNetwork` need
  separate isolation. Install it before setting `networkPolicy.enabled=false`.
  Retain the node firewall rules for public media ports.

## Roll back the shared SFU's chart

The shared SFU has only the chart's policy. A chart before 0.4.0 has none, so
before going back to one, restore `gitops/livekit-sfu/networkpolicy.yaml` and
its Kustomization entry from Git, and check that Cilium has applied it.
