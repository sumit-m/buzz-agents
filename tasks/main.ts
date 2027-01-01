/** `buzz-tasks`: what the Channel Tasks plugin's tools do in Buzz Desktop, as
 * a command for agents that run on a server. All of it is the plugin's own
 * code; this gives it a command line, and the `buzz` command to read, sign and
 * post with. build.mjs makes it one file. */
import { execFile } from "node:child_process";
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";
import type { AgentClient } from "buzz-tasks/agent.ts";
import { bare } from "buzz-tasks/pictures.ts";
import type { RelayEvent } from "buzz-tasks/record.ts";
import type { Task } from "buzz-tasks/task.ts";
import { OPERATIONS, type Operation } from "buzz-tasks/tools.ts";

type Options = Record<string, string | boolean | string[] | undefined>;

const optionOf = (field: string) => field.replaceAll("_", "-");
/** The plugin's texts name its tools. */
const worded = (text: string) =>
  text.replace(/channel_tasks_(\w+)/g, "buzz-tasks $1");
/** And, in descriptions, their fields. */
const described = (text: string) =>
  worded(text).replace(/\b[a-z]+_[a-z]+\b/g, (field) => `--${optionOf(field)}`);
/** What is given without its name. */
const subjectOf = ({ properties, required }: Operation) =>
  ["task", "title"].find(
    (name) => name in properties && required.includes(name),
  );

/** Said otherwise here than to a tool. */
function aboutOf({ name, properties }: Operation, field: string) {
  if (field === "channel")
    return `The channel's id.${"task" in properties ? " Not needed with a task's link." : ""}`;
  if (field === "archived" && name === "edit")
    return "Archive it; --no-archived brings it back.";
  if (field === "scheduled")
    return "Say that you've set a timer for the task's start date. Use this instead of --waiting-reason.";
  const about = properties[field]?.description;
  return typeof about === "string" ? described(about) : undefined;
}

function usageOf(operation: Operation): string {
  const { name, required } = operation;
  const subject = subjectOf(operation);
  return [
    `buzz-tasks ${name}`,
    ...(subject ? [`<${subject}>`] : []),
    "--channel <id>",
    ...required
      .filter((field) => field !== subject)
      .map((field) => `--${optionOf(field)} <text>`),
  ].join(" ");
}

function helpOf(operation: Operation): string {
  const { description, properties } = operation;
  const subject = subjectOf(operation);
  const lines = Object.entries(properties)
    .filter(([field]) => field !== subject)
    .map(([field, { enum: values, items, type }]) => {
      const choices = values ?? (items as { enum?: unknown } | undefined)?.enum;
      const value = Array.isArray(choices)
        ? choices.join("|")
        : field === "files"
          ? "path"
          : "text";
      const about = [
        aboutOf(operation, field),
        type === "array" ? "Repeat it for more." : "",
        field === "notes" ? '"-" reads them from standard input.' : "",
      ];
      const option = `--${optionOf(field)}${type === "boolean" ? "" : ` <${value}>`}`;
      const lines = about
        .filter(Boolean)
        .join(" ")
        .replace(/\n(?=.)/g, "\n      ");
      return `  ${option}\n      ${lines}`.trimEnd();
    });
  return `${usageOf(operation)} [options]\n\n${described(description)}\n\n${lines.join("\n")}`;
}

const HELP = [
  "The tasks on a channel's task board.",
  ...OPERATIONS.map(
    (operation) =>
      `${usageOf(operation)}\n    ${described(operation.description)}`,
  ),
  "`buzz-tasks <command> --help` lists its options.",
].join("\n\n");

/** Options with their values in one piece, as a value may start with a dash,
 * which a checklist does. */
function joined(given: readonly string[], { properties }: Operation) {
  const known = (one: string) =>
    Object.keys(properties).find((field) => one === `--${optionOf(field)}`);
  const args: string[] = [];
  for (let at = 0; at < given.length; at++) {
    const [option = "", value] = given.slice(at, at + 2);
    const field = known(option);
    const takes = field && properties[field]?.type !== "boolean";
    if (takes && value !== undefined && !known(value.split("=", 1)[0] ?? "")) {
      args.push(`${option}=${value}`);
      at++;
    } else args.push(option);
  }
  return args;
}

function argsOf(operation: Operation, given: string[]) {
  const { properties } = operation;
  const { positionals, values } = parseArgs({
    args: joined(given, operation),
    allowPositionals: true,
    allowNegative: true,
    options: {
      help: { type: "boolean", short: "h" },
      ...Object.fromEntries(
        Object.entries(properties).map(([field, { type }]) => [
          optionOf(field),
          {
            type: type === "boolean" ? "boolean" : "string",
            multiple: type === "array",
          } as const,
        ]),
      ),
    },
  });
  const { help, ...options } = values as Options;
  const args: Record<string, unknown> = {};
  for (const field of Object.keys(properties))
    args[field] = options[optionOf(field)];
  const subject = subjectOf(operation);
  if (positionals.length) {
    if (!subject)
      throw new Error(
        `What is "${positionals.join(" ")}"? ${usageOf(operation)}`,
      );
    args[subject] = positionals.join(" ");
  }
  if (args.notes === "-") args.notes = readFileSync(0, "utf8");
  return { args, help: help === true };
}

/** Runs `buzz`, which has the agent's key and the relay. */
const buzz = (args: readonly string[], input = "") =>
  new Promise<string>((done, fail) => {
    const child = execFile(
      "buzz",
      args,
      { maxBuffer: 64 * 1024 * 1024 },
      (error, out, said) => {
        if (!error) return done(out);
        let message = said.trim() || error.message;
        try {
          message = JSON.parse(message).message ?? message;
        } catch {
          // In its own words, then.
        }
        fail(new Error(message));
      },
    );
    child.stdin?.end(input);
  });

async function clientOf(): Promise<AgentClient> {
  const url = process.env.BUZZ_RELAY_URL;
  if (!url) throw new Error("BUZZ_RELAY_URL isn't set.");
  const relayAuthorLookup = async () => {
    const response = await fetch(url.replace(/^ws/, "http"), {
      headers: { accept: "application/nostr+json" },
    });
    return ((await response.json()) as { self?: string }).self;
  };
  const [own, relayAuthor] = await Promise.all([
    buzz(["users", "get"]),
    relayAuthorLookup(),
  ]);
  const { pubkey } = [JSON.parse(own)].flat()[0] as { pubkey: string };
  return {
    pubkey,
    relayAuthor,
    query: async (filters) =>
      JSON.parse(await buzz(["raw", "query", "-"], JSON.stringify(filters))),
    async publish(template): Promise<RelayEvent> {
      const event = { ...template, created_at: Math.floor(Date.now() / 1000) };
      const said = await buzz(
        ["raw", "publish", "--event-json", "-"],
        JSON.stringify(event),
      );
      return { ...event, pubkey, id: JSON.parse(said).event_id };
    },
    read: (path) => readFile(path),
    async upload(data) {
      const folder = await mkdtemp(join(tmpdir(), "buzz-tasks-"));
      const path = join(folder, "file");
      try {
        await writeFile(path, await bare(new Uint8Array(data)));
        return JSON.parse(await buzz(["upload", "file", "--file", path]));
      } finally {
        await rm(folder, { recursive: true, force: true });
      }
    },
    opener: "run `buzz media get <address> --output <path>`",
  };
}

/** Tasks this agent has read in full, so that an edit doesn't write over a
 * change it hasn't seen. Its /tmp is its own and emptied when it restarts. */
const REMEMBERED = 100;
const memory = join(tmpdir(), "buzz-tasks");
function remembered(): Map<string, Task> {
  try {
    return new Map(JSON.parse(readFileSync(join(memory, "read.json"), "utf8")));
  } catch {
    return new Map();
  }
}
function remember(read: ReadonlyMap<string, Task>) {
  try {
    mkdirSync(memory, { recursive: true, mode: 0o700 });
    const next = join(memory, `${process.pid}.json`);
    const last = [...read].slice(-REMEMBERED);
    writeFileSync(next, JSON.stringify(last), { mode: 0o600 });
    renameSync(next, join(memory, "read.json"));
  } catch {
    // Only the check for unseen changes is lost.
  }
}

async function main([name, ...given]: string[]): Promise<string> {
  if (!name || ["help", "--help", "-h"].includes(name)) return HELP;
  const operation = OPERATIONS.find((one) => one.name === name);
  if (!operation)
    throw new Error(
      `No command "${name}". There are: ${OPERATIONS.map((one) => one.name).join(", ")}.`,
    );
  const { args, help } = argsOf(operation, given);
  if (help) return helpOf(operation);
  const read = remembered();
  try {
    return await operation.run(await clientOf(), {}, args, read);
  } finally {
    if (read.size) remember(read);
  }
}

main(process.argv.slice(2)).then(
  (said) => console.log(said),
  (error: unknown) => {
    const message = worded(error instanceof Error ? error.message : `${error}`);
    console.error(
      message.replace(
        /^(Give|Keep) (\w+)/,
        (_, verb, field) => `${verb} --${optionOf(field)}`,
      ),
    );
    process.exitCode = 1;
  },
);
