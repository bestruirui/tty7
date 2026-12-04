import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const descriptors = require(require.resolve("ts-proto-descriptors", {
  paths: [dirname(require.resolve("ts-proto"))],
}));
const root = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const checked = spawnSync("cargo", ["check", "-p", "tty7-proto", "--message-format=json"], {
  cwd: root,
  encoding: "utf8",
  stdio: ["ignore", "pipe", "inherit"],
});
if (checked.error) throw checked.error;
if (checked.status !== 0) process.exit(checked.status ?? 1);
const build = checked.stdout.split("\n").filter(Boolean).map((line) => JSON.parse(line))
  .find((message) => message.reason === "build-script-executed" && message.package_id.includes("tty7-proto"));
if (!build) throw new Error("tty7-proto build output is missing");
const descriptor = descriptors.FileDescriptorSet.decode(readFileSync(resolve(build.out_dir, "descriptor.bin")));
const request = descriptors.CodeGeneratorRequest.fromPartial({
  fileToGenerate: ["model.proto", "service.proto"],
  protoFile: descriptor.file,
  parameter: "onlyTypes=true,useJsonWireFormat=true,useOptionals=all,forceLong=string,outputServices=none,esModuleInterop=true",
});
const generated = spawnSync(process.execPath, [require.resolve("ts-proto")], {
  input: descriptors.CodeGeneratorRequest.encode(request).finish(),
  maxBuffer: 16 * 1024 * 1024,
});
if (generated.error) throw generated.error;
if (generated.status !== 0) throw new Error(generated.stderr.toString());
const response = descriptors.CodeGeneratorResponse.decode(generated.stdout);
if (response.error) throw new Error(response.error);
for (const file of response.file) {
  const destination = resolve(root, "crates/tty7-mobile/src/proto", file.name);
  mkdirSync(dirname(destination), { recursive: true });
  writeFileSync(destination, file.content);
}
