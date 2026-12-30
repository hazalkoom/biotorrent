import { readdirSync } from "node:fs";

// Each case creates and closes its own window. Load shared DOM dependencies once.
for (const filename of readdirSync(new URL(".", import.meta.url)).filter((name) => name.endsWith(".test.mjs")).sort()) {
  await import(new URL(filename, import.meta.url));
}
