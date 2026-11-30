# Paddock Kubernetes manifests.
#
# These files are SANITIZED TEMPLATES — placeholder values only. The real
# values (internal registry hostname, internal backend URLs, model names)
# are kept in gitignored local files next to these templates:
#   k8s/configmap.local.yaml
#   k8s/deployment.local.yaml
# (`.local.yaml` files are in .gitignore and must never be committed —
#  the repo is mirrored to a public GitHub repo.)
#
# The image is the one the Forgejo build pushes:
#   <registry>/paddock/paddock-server:<tag>
# (tags: `<sha>` and `latest`). Placeholder registry shown here as
# registry.example.com — set the real registry in the local deployment.local.yaml.
# The registry serves TLS — the cluster puller must trust it (e.g. a CA bundle
# in the cluster's trust store, or the imagePullPolicy handled by your infra).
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
#   # 1b. Create a DOCKER_CONFIG pull secret. The `docker-registry` secret
#       #    type is the standard helper:
#   kubectl -n paddock create secret docker-registry paddock-registry \
#     --docker-server=<registry-host> \
#     --docker-username=<registry-username> \
#     --docker-password=<registry-password>
#   # (Optionally add --docker-email=<email>.)
#
#   # 2. Make local versions of the config-bearing files (copy the template
#   #    and fill in real values; both files are gitignored):
#   cp k8s/configmap.yaml k8s/configmap.local.yaml    # set real vLLM/Ollama/llama.cpp URLs
#   cp k8s/deployment.yaml k8s/deployment.local.yaml  # set the real image:
#   #    e.g. ctr.my-registry.example.com:8443/paddock/paddock-server:latest
#
#   # 3. Apply: the skeleton (namespace, service) plus the REAL local files.
#   #    (The committed configmap/deployment templates are intentionally
#   #    left out — they point at placeholder hosts.)
#   # NOTE: use `-k`, never `-f k8s/kustomization.yaml`. The kustomization file
#   # is a build descriptor, not a Kubernetes resource.
#   kubectl apply -f k8s/namespace.yaml -f k8s/service.yaml \
#     -f k8s/configmap.local.yaml -f k8s/deployment.local.yaml
#
#   # 4. Check:
#   kubectl -n paddock get pods,svc
#   # -> the svc is type LoadBalancer; MetalLB assigns the EXTERNAL-IP
#   kubectl -n paddock get svc paddock -o jsonpath='{.status.loadBalancer.ingress[0].ip}'
#   kubectl -n paddock port-forward svc/paddock 8080:80
#   curl http://127.0.0.1:8080/health
#
# LoadBalancer endpoint: the service exposes Paddock on an external IP
# (port 80 -> app 8080). Note that Paddock's proxy API (/v1, /api/chat) is
# UNAUTHENTICATED — anyone who can reach the IP can use it. Protect the
# dashboard (OIDC or PADDOCK_DASHBOARD_TOKEN) and keep the endpoint on a
# private network/VLAN, or keep the service as ClusterIP.
#
# Secrets: paddock-secrets only carries credentials. The local config is in
# `paddock-config`; everything non-secret goes in the local ConfigMap.
#
# See the repository README for deployment notes and the Forgejo pipeline.
