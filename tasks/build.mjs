// Builds target/release/buzz-tasks, the agents' command for channel tasks:
// main.ts with the Channel Tasks plugin's code, as one file that needs only
// Node and `buzz`.
//
//   node tasks/build.mjs [--working-copy]
//
// The plugin is taken at the commit in plugin-commit; --working-copy takes the
// checkout as it is, to try a change to both. Sources (override with the
// variable):
//   BUZZ_TASKS_SRC   sumit-m/buzz-tasks checkout, after `pnpm install`
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  mkdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const target = join(here, "../target");
const work = join(target, "buzz-tasks");
const checkout =
  process.env.BUZZ_TASKS_SRC ?? join(homedir(), "src/buzz-tasks");
const run = (command, args, options) =>
  execFileSync(command, args, {
    stdio: ["pipe", "pipe", "inherit"],
    ...options,
  });

rmSync(work, { recursive: true, force: true });
mkdirSync(join(work, "plugin"), { recursive: true });
let plugin = checkout;
if (!process.argv.includes("--working-copy")) {
  plugin = join(work, "plugin");
  const commit = readFileSync(join(here, "plugin-commit"), "utf8").trim();
  const source = run("git", ["-C", checkout, "archive", commit], {
    maxBuffer: 64 * 1024 * 1024,
  });
  run("tar", ["-x", "-C", plugin], { input: source });
  symlinkSync(join(checkout, "node_modules"), join(plugin, "node_modules"));
}

const settings = join(work, "tsconfig.json");
writeFileSync(
  settings,
  JSON.stringify({
    extends: join(plugin, "tsconfig.json"),
    compilerOptions: {
      paths: { "buzz-tasks/*": [join(plugin, "src/*")] },
      typeRoots: [join(plugin, "node_modules/@types")],
    },
    include: [join(here, "main.ts")],
  }),
);
run(join(plugin, "node_modules/.bin/tsc"), ["-p", settings], {
  stdio: "inherit",
});

const { rolldown } = await import(
  pathToFileURL(createRequire(join(plugin, "package.json")).resolve("rolldown"))
    .href
);
const bundle = await rolldown({
  input: join(here, "main.ts"),
  platform: "node",
  resolve: { alias: { "buzz-tasks": join(plugin, "src") } },
  onLog(level, log) {
    if (level === "warn") throw new Error(log.message);
  },
});
const { output } = await bundle.generate({ format: "esm" });
if (output.length !== 1) throw new Error("The command must be a single file");
const file = join(target, "release/buzz-tasks");
mkdirSync(join(target, "release"), { recursive: true });
writeFileSync(file, `#!/opt/buzz-agents/node/bin/node\n${output[0].code}`);
chmodSync(file, 0o755);
console.log(`buzz-tasks ${Math.round(output[0].code.length / 1024)} KB`);
