#!/bin/sh
# Fetches the browser libraries the lab vendors (not in git): WebLLM (Apache-2.0), the in-browser
# LLM runtime on WebGPU. The model weights themselves are downloaded by the page on first use
# (Hugging Face, cached by the browser).
set -e
cd "$(dirname "$0")/.."
V=0.2.89
T=$(mktemp -d)
(cd "$T" && npm pack "@mlc-ai/web-llm@$V" >/dev/null && tar xzf mlc-ai-web-llm-$V.tgz)
mkdir -p web/vendor
cp "$T/package/lib/index.js" web/vendor/web-llm.js
cp "$T/package/LICENSE" web/vendor/web-llm.LICENSE 2>/dev/null || true
rm -rf "$T"
echo "web/vendor/web-llm.js: @mlc-ai/web-llm $V"
