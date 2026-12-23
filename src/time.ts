import { useEffect, useState } from "react";
import type { PublicAccount } from "./types";

// Re-renders once a second while something is counting down.
export function useTick(active: boolean) {
  const [, setTick] = useState(0);
  useEffect(() => {
    if (!active) return;
    const timer = window.setInterval(() => setTick((n) => n + 1), 1000);
    return () => clearInterval(timer);
  }, [active]);
}

export const passed = (time: string | null) => !!time && Date.parse(time) <= Date.now();

/** A wait that has run out is over, even before the next poll says so. */
export const availabilityOf = (account: PublicAccount) =>
  account.availability === "waiting" && passed(account.cooldown_until)
    ? "ready"
    : account.availability;

export function timeLeft(until: string) {
  const minutes = Math.max(1, Math.ceil((Date.parse(until) - Date.now()) / 60_000));
  return minutes <= 60 ? `${minutes} min` : `${Math.ceil(minutes / 60)} h`;
}

export const clockTime = (time: string) =>
  new Date(time).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
