import Lean.Data.Json
import CrunchMouseKernel

open Lean (Json ToJson FromJson)
open CrunchMouseKernel

namespace KernelServer

def parseMode (s : String) : Except String OperationMode :=
  match s.toUpper with
  | "STRICT_ISOLATED" | "STRICTISOLATED" => .ok .strictIsolated
  | "COOPERATIVE" => .ok .cooperative
  | "EXCLUSIVE" => .ok .exclusive
  | other => .error s!"unknown mode: {other}"

def modeToString : OperationMode → String
  | .strictIsolated => "STRICT_ISOLATED"
  | .cooperative => "COOPERATIVE"
  | .exclusive => "EXCLUSIVE"

def parseStatus (s : String) : Except String AgentStatus :=
  match s.toLower with
  | "idle" => .ok .idle
  | "working" => .ok .working
  | "paused" => .ok .paused
  | "paused_by_human" => .ok .pausedByHuman
  | "stopped" => .ok .stopped
  | "emergency_stopped" => .ok .emergencyStopped
  | other => .error s!"unknown agent status: {other}"

def statusToString : AgentStatus → String
  | .idle => "idle"
  | .working => "working"
  | .paused => "paused"
  | .pausedByHuman => "paused_by_human"
  | .stopped => "stopped"
  | .emergencyStopped => "emergency_stopped"

def parseLockMode (s : String) : Except String LockMode :=
  match s.toLower with
  | "shared_read" => .ok .sharedRead
  | "exclusive_write" => .ok .exclusiveWrite
  | other => .error s!"unknown lock_mode: {other}"

def lockModeToString : LockMode → String
  | .sharedRead => "shared_read"
  | .exclusiveWrite => "exclusive_write"

def getStr (j : Json) (k : String) : Except String String :=
  match j.getObjVal? k with
  | .ok v => v.getStr?
  | .error e => .error s!"missing string field '{k}': {e}"

def getOptBool (j : Json) (k : String) (defaultVal : Bool) : Bool :=
  match j.getObjVal? k with
  | .ok v =>
    match v.getBool? with
    | .ok b => b
    | .error _ => defaultVal
  | .error _ => defaultVal

def getOptNat (j : Json) (k : String) (defaultVal : Nat) : Nat :=
  match j.getObjVal? k with
  | .ok v =>
    match v.getNat? with
    | .ok n => n
    | .error _ => defaultVal
  | .error _ => defaultVal

def getOptStrList (j : Json) (k : String) : List String :=
  match j.getObjVal? k with
  | .ok v =>
    match v.getArr? with
    | .ok arr => arr.toList.filterMap (fun x => x.getStr?.toOption)
    | .error _ => []
  | .error _ => []

def parseResource (j : Json) : Except String ResourceKind := do
  let kind ← getStr j "kind"
  match kind with
  | "window" =>
    let wid ← getStr j "window_id"
    return .window wid
  | "ui_element" =>
    let wid ← getStr j "window_id"
    let eid ← getStr j "element_id"
    return .uiElement wid eid
  | "process" =>
    let pid := getOptNat j "pid" 0
    return .process pid
  | "app_session" =>
    let app ← getStr j "app_name"
    return .appSession app
  | "clipboard" => return .clipboard
  | "foreground_focus" => return .foregroundFocus
  | "physical_input" => return .physicalInput
  | "display_configuration" => return .displayConfiguration
  | other => .error s!"unknown resource kind: {other}"

def resourceToJson : ResourceKind → Json
  | .window wid => Json.mkObj [("kind", "window"), ("window_id", wid)]
  | .uiElement wid eid => Json.mkObj [("kind", "ui_element"), ("window_id", wid), ("element_id", eid)]
  | .process pid => Json.mkObj [("kind", "process"), ("pid", pid)]
  | .appSession app => Json.mkObj [("kind", "app_session"), ("app_name", app)]
  | .clipboard => Json.mkObj [("kind", "clipboard")]
  | .foregroundFocus => Json.mkObj [("kind", "foreground_focus")]
  | .physicalInput => Json.mkObj [("kind", "physical_input")]
  | .displayConfiguration => Json.mkObj [("kind", "display_configuration")]

def parseRequest (j : Json) : Except String Request := do
  let kind ← getStr j "type"
  match kind with
  | "register_agent" =>
    let aid ← getStr j "agent_id"
    let allowAll := getOptBool j "allow_all_windows" true
    let allowed := getOptStrList j "allowed_windows"
    return .registerAgent aid allowAll allowed
  | "assign_window" =>
    let aid ← getStr j "agent_id"
    let wid ← getStr j "window_id"
    return .assignWindow aid wid
  | "unassign_window" =>
    let aid ← getStr j "agent_id"
    let wid ← getStr j "window_id"
    return .unassignWindow aid wid
  | "acquire_resource" =>
    let aid ← getStr j "agent_id"
    let rJson ← j.getObjVal? "resource"
    let res ← parseResource rJson
    let lmStr ← getStr j "lock_mode"
    let lm ← parseLockMode lmStr
    return .acquireResource aid res lm
  | "register_wait" =>
    let aid ← getStr j "agent_id"
    let rJson ← j.getObjVal? "resource"
    let res ← parseResource rJson
    return .registerWait aid res
  | "release_resource" =>
    let aid ← getStr j "agent_id"
    let rJson ← j.getObjVal? "resource"
    let res ← parseResource rJson
    return .releaseResource aid res
  | "release_agent" =>
    let aid ← getStr j "agent_id"
    return .releaseAgent aid
  | "execute_action" =>
    let aid ← getStr j "agent_id"
    let wid ← getStr j "window_id"
    let phys := getOptBool j "requires_physical_input" false
    return .executeAction aid wid phys
  | "handoff_window" =>
    let fromA ← getStr j "from_agent_id"
    let toA ← getStr j "to_agent_id"
    let wid ← getStr j "window_id"
    return .handoffWindow fromA toA wid
  | "transition_agent" =>
    let aid ← getStr j "agent_id"
    let stStr ← getStr j "to_status"
    let st ← parseStatus stStr
    return .transitionAgent aid st
  | "emergency_stop" =>
    let reason := match getStr j "reason" with | .ok s => s | .error _ => "emergency_stop"
    return .emergencyStop reason
  | "reset_emergency_stop" =>
    return .resetEmergencyStop
  | "set_mode" =>
    let mStr ← getStr j "mode"
    let m ← parseMode mStr
    return .setMode m
  | other => .error s!"unknown request type: {other}"

def stateToJson (s : KernelState) : Json :=
  let agentsJson := s.agents.map (fun a =>
    Json.mkObj [
      ("agent_id", a.agentId),
      ("status", statusToString a.status),
      ("allow_all_windows", a.allowAllWindows),
      ("allowed_windows", Json.arr (a.allowedWindows.map Json.str).toArray)
    ])
  let locksJson := s.locks.map (fun l =>
    Json.mkObj [
      ("resource", resourceToJson l.resource),
      ("holder", l.holder),
      ("lock_mode", lockModeToString l.mode)
    ])
  Json.mkObj [
    ("mode", modeToString s.mode),
    ("emergency_stopped", s.emergencyStopped),
    ("agents", Json.arr agentsJson.toArray),
    ("locks", Json.arr locksJson.toArray),
    ("waits_count", s.waits.length)
  ]

def handleLine (state : KernelState) (line : String) : KernelState × Json :=
  match Json.parse line with
  | .error err =>
    (state, Json.mkObj [("ok", false), ("error", s!"json parse error: {err}")])
  | .ok j =>
    match getStr j "cmd" with
    | .error err =>
      (state, Json.mkObj [("ok", false), ("error", err)])
    | .ok "health" =>
      (state, Json.mkObj [
        ("ok", true),
        ("kernel", "crunch-mouse-kernel"),
        ("version", "0.1.0"),
        ("theorems", 7),
        ("mode", modeToString state.mode)
      ])
    | .ok "reset" =>
      let mode := match getStr j "mode" with
        | .ok mStr => match parseMode mStr with | .ok m => m | .error _ => .strictIsolated
        | .error _ => .strictIsolated
      let next := KernelState.initial mode
      (next, Json.mkObj [("ok", true), ("mode", modeToString next.mode)])
    | .ok "get_state" =>
      (state, Json.mkObj [("ok", true), ("state", stateToJson state)])
    | .ok "check_step" =>
      match j.getObjVal? "request" with
      | .error err =>
        (state, Json.mkObj [("ok", false), ("error", s!"missing request: {err}")])
      | .ok reqJson =>
        match parseRequest reqJson with
        | .error err =>
          (state, Json.mkObj [("ok", false), ("error", err)])
        | .ok req =>
          match step state req with
          | .accept next =>
            (next, Json.mkObj [("ok", true), ("decision", "accept")])
          | .reject reason =>
            (state, Json.mkObj [("ok", true), ("decision", "reject"), ("reason", reason)])
    | .ok other =>
      (state, Json.mkObj [("ok", false), ("error", s!"unknown cmd: {other}")])

partial def loop (stdin : IO.FS.Stream) (stdout : IO.FS.Stream) (state : KernelState) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then
    return ()
  let trimmed := line.trimAscii.toString
  if trimmed.isEmpty then
    loop stdin stdout state
  else
    let (nextState, resp) := handleLine state trimmed
    stdout.putStrLn resp.compress
    stdout.flush
    loop stdin stdout nextState

end KernelServer

def main : IO Unit := do
  let stdin ← IO.getStdin
  let stdout ← IO.getStdout
  KernelServer.loop stdin stdout (KernelState.initial .strictIsolated)
