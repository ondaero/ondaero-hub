# SPDX-License-Identifier: GPL-3.0-or-later
FROM python:3.13-slim
RUN pip install --no-cache-dir "aiohttp>=3.9,<4" "cryptography>=41" \
    && useradd --system --home /data --uid 10001 ondaero \
    && mkdir /data && chown ondaero /data
WORKDIR /app
COPY ondaero_hub ./ondaero_hub
USER ondaero
ENV ONDAERO_HUB_DB=/data/sync.db PYTHONUNBUFFERED=1
VOLUME /data
# 47801: devices (TLS). 47802/udp: found on the local network.
EXPOSE 47801 47802/udp
CMD ["python", "-m", "ondaero_hub"]
