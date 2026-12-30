#!/bin/bash

set -e

cd extras
pnpm install

# Build for browsers (bundler, web)
pnpm exec tsup launcher --format esm --platform browser --out-dir ../dist/launcher/browser *.ts

# Build for node
pnpm exec tsup launcher --format esm,cjs --platform node --out-dir ../dist/launcher/node *.ts
