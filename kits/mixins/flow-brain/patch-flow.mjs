#!/usr/bin/env node
// Build-time adjustments to the installed Flow release bundle:
// 1. Make BrainEmbeddings load the pre-baked/seeded EmbeddingGemma GGUF offline-first
//    without triggering a Hugging Face HTTP HEAD request via ipull/createModelDownloader.
// 2. Store command-lock.sqlite under writable FLOW_INSTANCE_HOME instead of read-only
//    FLOW_RELEASE_HOME (/opt/flow-brain), so unprivileged sandbox users can invoke `flow`
//    while /opt/flow-brain remains immutable.
import * as fs from "node:fs";
import * as path from "node:path";

const releaseDir = fs.realpathSync(process.argv[2] || "/opt/flow-brain/current");

// 1. Offline-first BrainEmbeddings model loading
const embPath = path.join(releaseDir, "apps/server/src/brain/embeddings.ts");
const embSource = fs.readFileSync(embPath, "utf8");
const embTarget = [
  "        const downloader = await createModelDownloader({",
  '          modelUri: "hf:ggml-org/embeddinggemma-300M-GGUF/embeddinggemma-300M-Q8_0.gguf",',
  "          dirPath: this.directory,",
  "        });",
  "        const modelPath = await downloader.download();",
].join("\n");

if (!embSource.includes(embTarget)) {
  throw new Error(`Unexpected embeddings.ts structure at ${embPath}; offline patch target not found.`);
}

const embReplacement = [
  '        const cachedModelPath = `${this.directory}/hf_ggml-org_embeddinggemma-300M-Q8_0.gguf`;',
  '        const prebakedModelPath = "/opt/flow-brain/models/hf_ggml-org_embeddinggemma-300M-Q8_0.gguf";',
  "        let modelPath: string | undefined;",
  "        for (const candidate of [cachedModelPath, prebakedModelPath]) {",
  "          try {",
  "            const st = await NodeFSP.stat(candidate);",
  "            if (st.isFile() && st.size > 0) {",
  "              modelPath = candidate;",
  "              break;",
  "            }",
  "          } catch {}",
  "        }",
  "        if (!modelPath) {",
  "          const downloader = await createModelDownloader({",
  '            modelUri: "hf:ggml-org/embeddinggemma-300M-GGUF/embeddinggemma-300M-Q8_0.gguf",',
  "            dirPath: this.directory,",
  "          });",
  "          modelPath = await downloader.download();",
  "        }",
].join("\n");

fs.writeFileSync(embPath, embSource.replace(embTarget, embReplacement), "utf8");

// 2. Keep command-lock.sqlite in writable FLOW_INSTANCE_HOME
const relPath = path.join(releaseDir, "scripts/flow-release.mjs");
const relSource = fs.readFileSync(relPath, "utf8");
const lockTarget = '  const commandLock = new DatabaseSync(join(home, "command-lock.sqlite"));';

if (!relSource.includes(lockTarget)) {
  throw new Error(`Unexpected flow-release.mjs structure at ${relPath}; command-lock target not found.`);
}

const lockReplacement = [
  "  const commandLockDir = process.env.FLOW_INSTANCE_HOME || home;",
  "  await fs.mkdir(commandLockDir, { recursive: true, mode: 0o700 });",
  '  const commandLock = new DatabaseSync(join(commandLockDir, "command-lock.sqlite"));',
].join("\n");

fs.writeFileSync(relPath, relSource.replace(lockTarget, lockReplacement), "utf8");
console.log(`Patched Flow release at ${releaseDir} for offline embeddings and read-only FLOW_RELEASE_HOME.`);
