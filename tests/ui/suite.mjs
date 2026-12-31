import { readdirSync } from "node:fs";
import { registeredTestCount } from "./harness.mjs";

// Each case creates and closes its own window. Load shared DOM dependencies once.
const modules = readdirSync(new URL(".", import.meta.url)).filter((name) => name.endsWith(".test.mjs"));
if (!modules.length) throw new Error("No UI test modules found");
for (const filename of modules.sort()) {
  const before = registeredTestCount();
  await import(new URL(filename, import.meta.url));
  if (registeredTestCount() === before) throw new Error(filename + " registered no tests through harness.mjs");
}
