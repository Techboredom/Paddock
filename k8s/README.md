# Paddock Kubernetes manifests.
#
# The image is the one the Forgejo build pushes:
#   ctr.int.techboredom.com:8443/paddock/padock-server:<tag>
# (tags: `<sha>` and `latest`). If your cluster pulls from a different
# registry, edit `image:` in deployment.yaml before applying. The registry
# serves TLS on 8443 — the cluster puller must trust it (e.g. a CA bundle in
# the cluster's trust store, or the `imagePullPolicy` handled by your infra).
#
# Quick start:
#
#   # 1. Create the namespace and the secret (never commit the secret)
#   kubectl apply -f k8s/namespace.yaml
#   kubectl -n paddock create secret generic paddock-secrets \
#     --from-literal=PADDOCK_DASHBOARD_TOKEN='change-me-at-least-16-chars' \
#     --from-literal=PADDOCK_OIDC_CLIENT_SECRET=''  # empty for public PKCE clients
#
#   # 2. Edit the ConfigMap env values if needed, then apply:
#   kubectl apply -k k8s/
#
#   # 3. Check:
#   kubectl -n paddock get pods,svc
#   kubectl -n paddock port-forward svc/paddock 8080:80
#   curl http://127.0.0.1:8080/health
#
# Secrets: paddock-secrets only carries credentials (leaving
# PADDOCK_DASHBOARD_TOKEN empty is fine — the dashboard will then be
# unauthenticated, which you should not expose to untrusted networks).
# Other non-secret config goes in paddock-config (configmap.yaml).
#
# See the repository README for deployment notes and the Forgejo pipeline.
