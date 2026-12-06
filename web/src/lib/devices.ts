// The devices this browser trusts (their public IDs only).
import { parseDeviceId, ready, sameDevice } from "./core";
import * as db from "./db";
import type { DeviceInfo } from "./keys";

export type { DeviceInfo };

export interface Trusted extends DeviceInfo {
  added: number;
  /**
   * What is needed to connect to this device over the local network without its answer code: the fingerprint (hex)
   * of the certificate it connected with last time, and when that was. See `lan.ts`.
   */
  link?: { certificate: string; seen: number };
}

export async function trustedDevices(): Promise<Trusted[]> {
  const list = (await db.get<Trusted[]>("kv", "devices")) ?? [];
  // (Records from before post-quantum keys do not say what kind they are, nor those from before the strongest ones
  // whether they hold them.)
  const unsaid = (d: Trusted) => d.classic === undefined || d.strongest === undefined;
  if (list.some(unsaid)) await ready();
  return list.map((d) => (unsaid(d) ? { ...d, ...(parseDeviceId(d.id) as DeviceInfo), name: d.name } : d));
}

export async function inspect(idString: string): Promise<DeviceInfo> {
  await ready();
  return parseDeviceId(idString.trim()) as DeviceInfo;
}

/** 0: older keys only; 1: the earlier post-quantum keys (ML-KEM-768, ML-DSA-65); 2: the strongest. */
const strength = (d: DeviceInfo) => (!d.pq ? 0 : d.strongest ? 2 : 1);

/**
 * Trusts a device. One that is trusted with weaker keys (its older keys only, or the earlier post-quantum ones) and now
 * shows its ID with stronger keys is not added a second time: its record takes the new keys (and keeps what else is
 * known of it). Returns "upgraded" then.
 */
export async function trust(info: DeviceInfo, name: string): Promise<"added" | "upgraded"> {
  const list = await trustedDevices();
  await ready();
  // The same device going by its keys, not by its fingerprint: that is short enough for someone to make keys with
  // the fingerprint of a trusted device, which would then take that device's place under its name.
  const known = list.find((d) => sameDevice(d.id, info.id, true));
  if (known) {
    if (sameDevice(known.id, info.id, false)) throw new Error("This device is already trusted.");
    if (strength(known) > strength(info)) {
      const keys = known.strongest ? "its strongest post-quantum keys" : "post-quantum keys";
      throw new Error(`This device is already trusted as “${known.name}”, with ${keys}; this is its ID from before them.`);
    }
    if (strength(known) === strength(info)) {
      throw new Error(
        `“${known.name}” is trusted with other post-quantum keys than this ID shows. If the device made itself new keys, remove it first; if not, this is not its ID.`,
      );
    }
    if (list.some((d) => d !== known && d.name === name)) throw new Error(`A device is already named “${name}”.`);
    Object.assign(known, info, { name });
    await db.put("kv", list, "devices");
    return "upgraded";
  }
  if (list.some((d) => d.name === name)) throw new Error(`A device is already named “${name}”.`);
  list.push({ ...info, name, added: Date.now() });
  await db.put("kv", list, "devices");
  return "added";
}

/**
 * Remembers the certificate a trusted device connected with. `id`: the ID it introduced itself with, which is that of
 * a trusted device only if it holds the very same keys. Returns its name, or undefined if it is not trusted.
 */
export async function rememberLink(id: string, certificate: string): Promise<string | undefined> {
  const list = await trustedDevices();
  await ready();
  const device = list.find((d) => sameDevice(d.id, id, false));
  if (!device) return undefined;
  device.link = { certificate, seen: Date.now() };
  await db.put("kv", list, "devices");
  return device.name;
}

export async function forget(fingerprint: string): Promise<void> {
  const list = (await trustedDevices()).filter((d) => d.fingerprint !== fingerprint);
  await db.put("kv", list, "devices");
}
