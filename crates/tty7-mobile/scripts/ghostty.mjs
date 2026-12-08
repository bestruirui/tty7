import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync, copyFileSync, renameSync, rmSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const manifest = readFileSync(resolve(root, "crates/tty7-ghostty/Cargo.toml"), "utf8").replaceAll("\r\n", "\n");
const metadata = manifest.split("[package.metadata.ghostty]\n")[1].split("\n[")[0];
const version = /^version = "(.+)"$/m.exec(metadata)[1];
const appVersion = /^app-version = "(.+)"$/m.exec(metadata)[1];
const checksum = /^sha256 = "(.+)"$/m.exec(metadata)[1];
const patch = readFileSync(resolve(root, "crates/tty7-ghostty/patches/wasm.patch"), "utf8").replaceAll("\r\n", "\n");
const revision = createHash("sha256").update(patch).digest("hex").slice(0, 16);
const directory = resolve(root, "target/ghostty-wasm", version, revision);
const source = resolve(directory, `ghostty-vt-${version}`);
const output = resolve(directory, "zig-out/bin/ghostty-vt.wasm");
mkdirSync(directory, { recursive: true });
if (!existsSync(resolve(source, "build.zig"))) {
  const response = await fetch(`https://codeload.github.com/ghostty-org/ghostty/tar.gz/refs/tags/vt-${version}`);
  if (!response.ok) throw new Error(`Ghostty source download failed: ${response.status}`);
  const bytes = Buffer.from(await response.arrayBuffer());
  if (createHash("sha256").update(bytes).digest("hex") !== checksum) throw new Error("Ghostty source checksum mismatch");
  const archive = resolve(directory, "source.tar.gz");
  writeFileSync(archive, bytes);
  const staging = resolve(directory, "download");
  mkdirSync(staging, { recursive: true });
  const extracted = spawnSync("tar", ["-xf", archive, "-C", staging], { stdio: "inherit" });
  if (extracted.error) throw extracted.error;
  if (extracted.status !== 0) process.exit(extracted.status ?? 1);
  const prepared = resolve(staging, `ghostty-vt-${version}`);
  // 固定版本的补丁严格匹配原行，不按近似上下文或偏移尝试应用。
  for (const file of patch.split(/^--- a\//m).slice(1)) {
    const name = file.slice(0, file.indexOf("\n"));
    const destination = resolve(prepared, name);
    const original = readFileSync(destination, "utf8").replaceAll("\r\n", "\n").split("\n");
    let shift = 0;
    for (const hunk of file.split(/^@@ /m).slice(1)) {
      const header = /^-(\d+),(\d+) \+\d+,(\d+) @@[^\n]*\n/.exec(hunk);
      if (!header) throw new Error(`Invalid Ghostty patch hunk: ${name}`);
      const lines = hunk.slice(header[0].length).split("\n");
      if (lines.at(-1) === "") lines.pop();
      const before = lines.filter(line => line[0] === " " || line[0] === "-").map(line => line.slice(1));
      const after = lines.filter(line => line[0] === " " || line[0] === "+").map(line => line.slice(1));
      const at = Number(header[1]) - 1 + shift;
      if (before.length !== Number(header[2]) || after.length !== Number(header[3]) || before.some((line, index) => original[at + index] !== line)) {
        throw new Error(`Ghostty patch does not match ${name}:${header[1]}`);
      }
      original.splice(at, before.length, ...after);
      shift += after.length - before.length;
    }
    writeFileSync(destination, original.join("\n"));
  }
  rmSync(source, { recursive: true, force: true });
  renameSync(prepared, source);
  rmSync(staging, { recursive: true });
  rmSync(archive);
}
if (!existsSync(output)) {
  const built = spawnSync(process.env.ZIG || "zig", ["build", "-Demit-lib-vt", "-Dtarget=wasm32-freestanding", "-Doptimize=ReleaseSmall", `-Dversion-string=${appVersion}`, `-Dlib-version-string=${version}`, "--prefix", resolve(directory, "zig-out")], { cwd: source, stdio: "inherit" });
  if (built.error) throw built.error;
  if (built.status !== 0) process.exit(built.status ?? 1);
}
const destination = resolve(root, "crates/tty7-mobile/public/ghostty-vt.wasm");
mkdirSync(dirname(destination), { recursive: true });
copyFileSync(output, destination);
