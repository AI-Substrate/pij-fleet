import { spawnSync } from "node:child_process";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, describe, expect, it } from "vitest";

const INSTALL = resolve(import.meta.dirname, "install-pij-rs.sh");
const roots: string[] = [];

afterEach(() => {
	for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function executable(path: string, body: string): void {
	writeFileSync(path, `#!/bin/sh\n${body}\n`);
	chmodSync(path, 0o755);
}

function fixture(platform = "Darwin") {
	const root = mkdtempSync(join(tmpdir(), "pij-install-signing-"));
	roots.push(root);
	const bin = join(root, "tools");
	const home = join(root, "home");
	const config = join(root, "config");
	for (const path of [bin, home, join(config, "pij")]) mkdirSync(path, { recursive: true });
	const artifact = join(root, "pij-rs");
	const log = join(root, "codesign.log");
	const installed = join(home, ".local/share/pij/bin/pij-rs");
	executable(artifact, 'echo "fixture binary"');
	executable(join(bin, "uname"), `echo ${platform}`);
	executable(
		join(bin, "codesign"),
		[
			'printf "%s\\n" "$*" >> "$SIGN_LOG"',
			'case "$1" in',
			'--force) [ "$FAIL_SIGN" != 1 ] || exit 1 ;;',
			'--verify) [ "$FAIL_VERIFY" != 1 ] || exit 1 ;;',
			"esac",
		].join("\n"),
	);
	const env = {
		...process.env,
		HOME: home,
		XDG_CONFIG_HOME: config,
		PATH: `${bin}:${process.env.PATH}`,
		PIJ_CODESIGN_IDENTITY: undefined,
		SIGN_LOG: log,
		FAIL_SIGN: undefined,
		FAIL_VERIFY: undefined,
	};
	const install = (extra: NodeJS.ProcessEnv = {}) =>
		spawnSync("sh", [INSTALL, artifact], { env: { ...env, ...extra }, encoding: "utf8" });
	return { root, artifact, log, installed, config, install };
}

describe("install-pij-rs signing (never the real home, keychain, or signer)", () => {
	it("signs a temporary copy with a machine-local identity and verifies before publishing", () => {
		const f = fixture();
		writeFileSync(join(f.config, "pij/codesign-identity"), "Apple Development: fixture\n");
		const run = f.install();
		expect(run.status, run.stderr).toBe(0);
		const log = readFileSync(f.log, "utf8");
		expect(log).toContain(
			"--force --options runtime --timestamp=none --identifier dev.pij.pij-rs --sign Apple Development: fixture",
		);
		expect(log).toContain("--verify --strict --verbose=2");
		expect(log).toContain("--display --requirements -");
		expect(log).not.toContain("--entitlements");
		expect(log).toContain("/.pij-rs.");
		expect(readFileSync(f.installed, "utf8")).toBe(readFileSync(f.artifact, "utf8"));
	});

	it("lets the environment override the config and warns/ad-hoc signs when unconfigured", () => {
		const f = fixture();
		const fallback = f.install();
		expect(fallback.status, fallback.stderr).toBe(0);
		expect(fallback.stderr).toContain("WARNING");
		expect(readFileSync(f.log, "utf8")).toContain("--sign - ");
		writeFileSync(join(f.config, "pij/codesign-identity"), "config signer");
		const override = f.install({ PIJ_CODESIGN_IDENTITY: "override signer" });
		expect(override.status, override.stderr).toBe(0);
		expect(readFileSync(f.log, "utf8")).toContain("--sign override signer ");
	});

	it.each([
		"FAIL_SIGN",
		"FAIL_VERIFY",
	])("preserves the installed binary and removes only its temp copy on %s", (failure) => {
		const f = fixture();
		expect(f.install().status).toBe(0);
		const old = readFileSync(f.installed, "utf8");
		executable(f.artifact, 'echo "replacement"');
		const run = f.install({ [failure]: "1", PIJ_CODESIGN_IDENTITY: "configured signer" });
		expect(run.status).not.toBe(0);
		expect(readFileSync(f.installed, "utf8")).toBe(old);
		expect(readdirSync(join(f.installed, ".."))).toEqual(["pij-rs"]);
	});

	it("skips every signing launch on Linux even when an identity is configured", () => {
		const f = fixture("Linux");
		const run = f.install({ PIJ_CODESIGN_IDENTITY: "not present on CI" });
		expect(run.status, run.stderr).toBe(0);
		expect(existsSync(f.log)).toBe(false);
	});
});
