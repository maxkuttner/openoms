import { useEffect, useState } from "react";

/** The current time, re-rendering every `ms` (for ages such as "12 s" that must tick). */
export function useNow(ms = 1000): Date {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), ms);
    return () => clearInterval(t);
  }, [ms]);
  return now;
}
