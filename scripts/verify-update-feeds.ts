#!/usr/bin/env bun

// Fail before creating a release if the macOS feed points at a missing asset,
// uses a mutable URL, or signs bytes the shipping public key cannot verify.
import { createPublicKey, verify } from "node:crypto";
import { join } from "node:path";

async function appPublicKey(): Promise<string> {
  const plist = await Bun.file(
    join(import.meta.dir, "../resources/Info.plist"),
  ).text();
  const key = plist
    .split("<key>SUPublicEDKey</key>")[1]
    ?.split("<string>")[1]
    ?.split("</string>")[0]
    ?.trim();
  if (!key) throw new Error("resources/Info.plist has no SUPublicEDKey");
  return key;
}

function parseAppcast(xml: string) {
  return xml
    .split("<item>")
    .slice(1)
    .flatMap((chunk) => {
      const item = chunk.split("</item>")[0] ?? "";
      const enclosure = item.split("<enclosure")[1]?.split(">")[0] ?? "";
      const attribute = (name: string) =>
        enclosure.split(`${name}="`)[1]?.split('"')[0];
      const version =
        item.split("<sparkle:shortVersionString>")[1]?.split("<")[0]?.trim() ??
        attribute("sparkle:shortVersionString");
      const url = attribute("url");
      const signature = attribute("sparkle:edSignature");
      if (!version || !url || !signature) return [];
      return [
        {
          version,
          url,
          signature,
          length: Number.parseInt(attribute("length") ?? "0", 10) || 0,
        },
      ];
    });
}

export async function verifyUpdateFeeds(
  assetsDir: string,
  version: string,
  downloadUrlPrefix: string,
  publicKey: string,
): Promise<void> {
  const key = createPublicKey({
    key: Buffer.concat([
      Buffer.from("302a300506032b6570032100", "hex"),
      Buffer.from(publicKey, "base64"),
    ]),
    format: "der",
    type: "spki",
  });
  const feed = "appcast.xml";
  const archive = `Raku-${version}.zip`;
  const xml = await Bun.file(join(assetsDir, feed)).text();
  const items = parseAppcast(xml).filter((item) => item.version === version);
  if (items.length !== 1) {
    throw new Error(`${feed} must contain one signed item for ${version}`);
  }
  const item = items[0]!;
  if (item.url !== `${downloadUrlPrefix}${archive}`) {
    throw new Error(
      `${feed} does not point to this GitHub release's ${archive}`,
    );
  }
  const bytes = await Bun.file(join(assetsDir, archive)).arrayBuffer();
  if (item.length !== bytes.byteLength) {
    throw new Error(`${feed} declares the wrong length for ${archive}`);
  }
  if (
    !verify(
      null,
      Buffer.from(bytes),
      key,
      Buffer.from(item.signature, "base64"),
    )
  ) {
    throw new Error(`${feed} has an invalid signature for ${archive}`);
  }
  console.log(`Verified ${feed} → ${archive}`);
}

if (import.meta.main) {
  const [assetsDir, version] = process.argv.slice(2);
  const prefix = process.env.RAKU_DOWNLOAD_URL_PREFIX;
  if (!assetsDir || !version || !prefix) {
    throw new Error(
      "usage: RAKU_DOWNLOAD_URL_PREFIX=<release-url> bun scripts/verify-update-feeds.ts <assets-dir> <version>",
    );
  }
  await verifyUpdateFeeds(assetsDir, version, prefix, await appPublicKey());
}
