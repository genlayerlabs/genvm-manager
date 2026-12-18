FROM debian:13.8

ENV PATH="/extra_path:${PATH}"
ENV DEBIAN_FRONTEND=noninteractive
ENV PUPPETEER_SKIP_CHROMIUM_DOWNLOAD=true
ENV PUPPETEER_EXECUTABLE_PATH=/usr/bin/chromium

SHELL ["/bin/bash", "-c"]

RUN \
    set -ex && \
    uname -m ; \
    mkdir -p /extra_path/ ; \
    mkdir -p /wd/ ; \
    apt-get -y update ; \
    apt-get install -y --no-install-recommends \
        unzip \
        curl \
        tini \
        gnupg \
        ca-certificates \
        fonts-liberation \
        libasound2t64 \
        libatk-bridge2.0-0t64 \
        libatk1.0-0t64 \
        libcups2t64 \
        libdbus-1-3 \
        libdrm2 \
        libgtk-3-0t64 \
        libnspr4 \
        libnss3 \
        libx11-xcb1 \
        libxcomposite1 \
        libxdamage1 \
        libxrandr2 \
        xdg-utils \
        chromium \
        chromium-sandbox ; \
    curl -fsSL https://deb.nodesource.com/setup_24.x | bash - ; \
    apt-get install -y nodejs ; \
    apt-get clean ; \
    rm -rf /var/lib/apt/lists/* ; \
    true

HEALTHCHECK \
    --interval=30s \
    --timeout=10s \
    --retries=10 \
    --start-period=10s \
    CMD curl -sfG 'http://localhost:'"${PORT:-4444}"'/healthcheck' --data-urlencode mode=text --data-urlencode "url=${GVM_WEBDRIVER_HEALTHCHECK_URL:-https://test-server.genlayer.com/static/genvm/hello.html}" || exit 1

ENTRYPOINT ["/usr/bin/tini", "--"]

COPY ./src /src

RUN useradd -m appuser && chown -R appuser /wd && chown -R appuser /src
USER appuser

RUN \
    set -ex && \
    which chromium ; \
    cd /src/prj && npm ci ; \
    npm run build ; \
    true

WORKDIR /wd

CMD ["bash", "/src/start.sh"]
