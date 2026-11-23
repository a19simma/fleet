ARG NODE_IMAGE=node:24.22.3-bookworm-slim@sha256:dc26ae92c9fb15cf6b1d63e20f0944b2efe0f115b20e00be48fb23fceb061c54
FROM ${NODE_IMAGE}

RUN install -d -o node -g node /src/ui
USER node
WORKDIR /src/ui
COPY --chown=node:node ui/package.json ui/package-lock.json ui/.npmrc ./
RUN npm_config_cache=/tmp/npm-cache npm ci --no-audit --no-fund \
 && rm -rf /tmp/npm-cache \
 && sha256sum package.json package-lock.json .npmrc >/home/node/ui-manifest.sha256
