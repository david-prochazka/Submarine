import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Unlock } from "lucide-react";
import { useTextPrompt } from "../ui/confirm";

// Remembered login (remember_login.rs): this profile opens on this Mac with
// no password and no prompt. Off until turned on here or with the tick on
// the unlock page; either takes the profile's password. Shown only where the
// platform offers it.
export default function RememberLoginCard({ profile, card }: { profile: string; card: string }) {
  const textPrompt = useTextPrompt();
  const [offered, setOffered] = useState(false);
  const [on, setOn] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    (async () => {
      try {
        if (!(await invoke<boolean>("remember_login_support"))) return;
        const status = await invoke<boolean>("remember_login_status", { name: profile });
        if (!live) return;
        setOffered(true);
        setOn(status);
      } catch { /* not offered */ }
    })();
    return () => { live = false; };
  }, [profile]);

  if (!offered) return null;

  const toggle = async () => {
    setError(null);
    let password: string | null = null;
    if (!on) {
      password = await textPrompt({
        title: "Stay signed in on this Mac",
        message: "Enter this profile's password once. Its key is then kept in your Mac's keychain, and the profile opens by itself when the app starts.",
        placeholder: "Profile password",
        password: true,
        keepWhitespace: true,
        okLabel: "Stay signed in",
      });
      if (!password) return;
    }
    setBusy(true);
    try {
      if (on) await invoke("remember_login_disable", { name: profile });
      else await invoke("remember_login_enable", { password });
      setOn(!on);
    } catch (e) {
      const raw = String(e);
      if (raw.includes("WRONG_PASSWORD")) setError("That isn't this profile's password.");
      else if (!raw.includes("CANCELLED")) setError(`Couldn't change it: ${raw.replace(/^.*?\[[A-Z_]+\]\s*[A-Z_]*:?\s*/, "").trim() || raw}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className={card}>
      <div className="flex items-center justify-between gap-4">
        <div className="min-w-0">
          <div className="flex items-center gap-1.5 font-medium text-white">
            <Unlock size={14} className="text-primary shrink-0" aria-hidden /> Stay signed in on this Mac
          </div>
          <p className="text-[12px] text-zinc-500 leading-[16px] mt-0.5">
            Open this profile without its password, with no prompt. Anyone using your Mac account can then open it; use Touch ID instead to be asked each time.
          </p>
        </div>
        <button
          role="switch"
          aria-checked={on}
          aria-label="Stay signed in on this Mac"
          disabled={busy}
          onClick={() => void toggle()}
          className={`relative shrink-0 w-9 h-[22px] rounded-full transition-colors shadow-[inset_0_0_0_0.5px_var(--border-strong)] disabled:opacity-40 ${on ? "bg-primary" : "bg-white/[0.08]"}`}
        >
          <span className={`absolute top-0.5 left-0.5 w-[18px] h-[18px] rounded-full bg-snow shadow-[0_1px_2px_rgba(0,0,0,.3)] transition-transform ${on ? "translate-x-[14px]" : ""}`} />
        </button>
      </div>
      {error && <p role="alert" className="text-[11.5px] text-danger">{error}</p>}
    </section>
  );
}
