FROM --platform=linux/amd64 rust:1-bookworm

WORKDIR /workspace
COPY . .

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

CMD ["bash", "ci/conformance.sh"]
