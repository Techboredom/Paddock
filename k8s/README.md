# Paddock Kubernetes manifests.
#
# The image is the one the Forgejo build pushes:
#   ctr.int.techboredom.com:8443/paddock/paddock-server:<tag>
# (tags: `<sha>` and `latest`). If your cluster pulls from a different
# registry, edit `image:` in deployment.yaml before applying. The registry
# serves TLS on 8443 — the cluster puller must trust it (e.g. a CA bundle in
# the cluster's trust store, or the `imagePullPolicy` handled by your infra).
#
# Quick start:
#
#   # 1. Create the namespace, the app secret and the pull secret (never
#   #    commit secrets):
#   kubectl apply -f k8s/namespace.yaml
#   kubectl -n paddock create secret generic paddock-secrets \
#     --from-literal=PADDOCK_DASHBOARD_TOKEN='change-me-at-least-16-chars' \
#     --from-literal=PADDOCK_OIDC_CLIENT_SECRET=''  # empty for public PKCE clients
#
#   # 1b. Create a DOCKER_CONFIG pull secret for the internal TLS registry.
#       #    The `docker-registry` secret type is the standard helper:
#   kubectl -n paddock create secret docker-registry paddock-registry \
#     --docker-server=ctr.int.techboredom.com:8443 \
#     --docker-username=<registry-username> \
#     --docker-password=<registry-password>
#   # (Optionally add --docker-email=<email>. If the registry serves a CA
#   #  that the cluster doesn't trust, push the CA in the registry config or
#   #  use --docker-config with an existing ~/.docker/config.json.)
#   # The deployment references it via imagePullSecrets -> paddock-registry.
#
#   # 2. Edit the ConfigMap env values if needed, then apply:
#   # NOTE: use `-k`, never `-f k8s/kustomization.yaml`. The kustomization file is
#   # a build descriptor, not a Kubernetes resource — applying it with -f fails with
#   # "no matches for kind \"Kustomization\" ... ensure CRDs are installed first".
#   kubectl apply -k k8s/
#
#   # 3. Check:
#   kubectl -n paddock get pods,svc
#   # -> the svc is type LoadBalancer; MetalLB assigns the EXTERNAL-IP
#   #    (watch for `EXTERNAL-IP` to resolve, ~a few seconds)
#   kubectl -n paddock get svc paddock -o jsonpath='{.status.loadBalancer.ingress[0].ip}'
#   kubectl -n paddock port-forward svc/paddock 8080:80
#   curl http://127.0.0.1:8080/health
#
# LoadBalancer endpoint: the service exposes Paddock on a MetalLB external IP
# (port 80 -> app 8080). Note that Paddock's proxy API (/v1, /api/chat) is
# UNAUTHENTICATED — anyone who can reach the IP can use it. Protect the
# dashboard (OIDC or PADDOCK_DASHBOARD_TOKEN) and keep the endpoint on a
# private network/VLAN, or keep the service as ClusterIP inside the cluster.
#
# Secrets: paddock-secrets only carries credentials (leaving
# PADDOCK_DASHBOARD_TOKEN empty is fine — the dashboard will then be
# unauthenticated, which you should not expose to untrusted networks).
# Other non-secret config goes in paddock-config (configmap.yaml).
#
# See the repository README for deployment notes and the Forgejo pipeline.
