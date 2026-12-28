FROM python:3.12-slim-bookworm
RUN apt-get update \
 && apt-get install -y --no-install-recommends iproute2 iptables curl procps \
 && rm -rf /var/lib/apt/lists/* \
 && pip install --no-cache-dir libtorrent==2.0.11
