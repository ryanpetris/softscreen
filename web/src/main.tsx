import { FormEvent, useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { Sender, SenderPhase, SenderState } from "./sender";
import { statsRows } from "./stats";
import logo from "../../packaging/icons/app.svg?inline";
import "./style.css";

const stoppable: SenderPhase[] = ["negotiating", "sharing", "reconnecting"];
// While a capture is held, these phases lead back to sharing it after pairing again.
const repairing: SenderPhase[] = ["connecting", "pairing", "picking"];

function App() {
  const sender = useRef<Sender | null>(null);
  // The sender the viewer stopped with Stop Cast, which returns to Connect.
  const endedByViewer = useRef<Sender | null>(null);
  const [state, setState] = useState<SenderState>({ active: true, hasCapture: false, phase: "connecting", message: "" });
  // An ended session's text stays visible until the next action.
  const [ended, setEnded] = useState("");
  const [pin, setPin] = useState("");
  const [showStats, setShowStats] = useState(false);
  const pinField = useRef<HTMLInputElement>(null);

  function connect() {
    let capturing = false;
    let previousError: SenderState["error"];
    const current = new Sender(next => {
      if (sender.current !== current) return;
      if (next.phase === "idle") {
        sender.current = null;
        setEnded(next.message);
        // A cast that held a capture returns straight to pairing, unless the viewer ended it.
        // Anything else, such as an unreachable receiver, waits for Connect so the page never
        // redials on its own.
        if (capturing && next.error !== "version-mismatch" && endedByViewer.current !== current) return connect();
      }
      capturing ||= next.hasCapture;
      const rejectedPin = next.error === "wrong-pin" && previousError !== "wrong-pin";
      previousError = next.error;
      if (rejectedPin || (next.phase !== "pin" && next.phase !== "pairing")) setPin("");
      setState(next);
    });
    sender.current = current;
    current.start();
  }

  useEffect(() => {
    const hide = () => {
      const current = sender.current;
      sender.current = null;
      current?.stop();
    };
    const show = (event: PageTransitionEvent) => {
      if (event.persisted) connect();
    };
    connect();
    window.addEventListener("pagehide", hide);
    window.addEventListener("pageshow", show);
    return () => {
      window.removeEventListener("pagehide", hide);
      window.removeEventListener("pageshow", show);
      hide();
    };
  }, []);

  useEffect(() => {
    if (state.error === "wrong-pin") pinField.current?.focus();
  }, [state.error]);

  function verify(event: FormEvent) {
    event.preventDefault();
    setEnded("");
    sender.current?.submitPin(pin);
  }

  function share() {
    setEnded("");
    void sender.current?.share();
  }

  const stop = () => sender.current?.stop();
  const stopCast = () => {
    endedByViewer.current = sender.current;
    stop();
  };
  const { phase, message, hasCapture } = state;

  // A submitted PIN stays on screen while the receiver checks it.
  if (phase === "pin" || (phase === "pairing" && pin !== "")) {
    const wrong = state.error === "wrong-pin";
    return (
      <section aria-labelledby="title">
        <h1 id="title"><img src={logo} alt="" />Softscreen</h1>
        <form onSubmit={verify}>
          <label htmlFor="pin">Connection PIN</label>
          <input id="pin" className="pin" value={pin} ref={pinField} autoFocus
            inputMode="numeric" autoComplete="off" spellCheck={false}
            aria-invalid={wrong} aria-describedby="pin-status"
            onChange={event => setPin(event.target.value.replace(/\D/g, "").slice(0, 6))} />
          <p id="pin-status" role="status" className={wrong ? "error" : undefined}>
            {wrong || phase === "pairing" ? message : ""}
          </p>
          <div className="controls">
            <button className="primary" disabled={phase !== "pin" || pin.length !== 6}>Verify</button>
          </div>
          {hasCapture && (
            <div className="controls pin-footer">
              <button type="button" className="danger" onClick={stopCast}>Stop Cast</button>
            </div>
          )}
        </form>
        {ended && <p>{ended}</p>}
      </section>
    );
  }

  // The way back comes before the main action, which is Stop while a cast runs.
  let controls;
  if (phase === "idle") {
    controls = <button className="primary" onClick={() => { setEnded(""); connect(); }}>Connect</button>;
  } else if (phase === "pair-again") {
    controls = (
      <>
        {hasCapture && <button className="danger" onClick={stopCast}>Stop Cast</button>}
        <button className="primary" onClick={() => sender.current?.pairAgain()}>Pair Again</button>
      </>
    );
  } else if (hasCapture && repairing.includes(phase)) {
    controls = <button className="danger" onClick={stopCast}>Stop Cast</button>;
  } else if (stoppable.includes(phase)) {
    controls = <button className="danger stop" onClick={stop}>Stop</button>;
  } else if (phase === "ready") {
    controls = <button className="primary" onClick={share}>Share</button>;
  }
  const waiting = phase === "idle" || phase === "connecting" || phase === "pairing" || phase === "ready";
  return (
    <section aria-labelledby="title">
      <h1 id="title"><img src={logo} alt="" />Softscreen</h1>
      {state.pairing === "pin" && (
        <p className="verified">
          <svg viewBox="0 0 256 256" aria-hidden="true"><polyline points="40 144 96 200 224 72" /></svg>
          PIN verified
        </p>
      )}
      <p role="status">{waiting && ended ? ended : message}</p>
      {controls && <div className="controls">{controls}</div>}
      {state.stats && stoppable.includes(phase) && (
        <details open={showStats} onToggle={event => setShowStats(event.currentTarget.open)}>
          <summary>Show Stats</summary>
          <dl>
            {statsRows(state.stats).map(([label, value]) => (
              <div key={label}><dt>{label}</dt><dd>{value}</dd></div>
            ))}
          </dl>
        </details>
      )}
    </section>
  );
}

createRoot(document.getElementById("root")!).render(<><link rel="icon" href={logo} /><App /></>);
