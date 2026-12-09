namespace CrunchMouseKernel

inductive OperationMode where
  | strictIsolated
  | cooperative
  | exclusive
  deriving DecidableEq, Repr

inductive AgentStatus where
  | idle
  | working
  | paused
  | pausedByHuman
  | stopped
  | emergencyStopped
  deriving DecidableEq, Repr

inductive ResourceKind where
  | window (windowId : String)
  | uiElement (windowId : String) (elementId : String)
  | process (pid : Nat)
  | appSession (appName : String)
  | clipboard
  | foregroundFocus
  | physicalInput
  | displayConfiguration
  deriving DecidableEq, Repr

inductive LockMode where
  | sharedRead
  | exclusiveWrite
  deriving DecidableEq, Repr

instance : BEq OperationMode := ⟨fun a b => decide (a = b)⟩
instance : LawfulBEq OperationMode where
  eq_of_beq h := of_decide_eq_true h
  rfl := decide_eq_true rfl

instance : BEq AgentStatus := ⟨fun a b => decide (a = b)⟩
instance : LawfulBEq AgentStatus where
  eq_of_beq h := of_decide_eq_true h
  rfl := decide_eq_true rfl

instance : BEq ResourceKind := ⟨fun a b => decide (a = b)⟩
instance : LawfulBEq ResourceKind where
  eq_of_beq h := of_decide_eq_true h
  rfl := decide_eq_true rfl

instance : BEq LockMode := ⟨fun a b => decide (a = b)⟩
instance : LawfulBEq LockMode where
  eq_of_beq h := of_decide_eq_true h
  rfl := decide_eq_true rfl

structure LockEntry where
  resource : ResourceKind
  holder : String
  mode : LockMode
  deriving DecidableEq, Repr, BEq

structure WaitEdge where
  waiter : String
  target : ResourceKind
  deriving DecidableEq, Repr, BEq

structure AgentRecord where
  agentId : String
  status : AgentStatus
  allowedWindows : List String
  allowAllWindows : Bool
  deriving DecidableEq, Repr, BEq

structure KernelState where
  mode : OperationMode
  emergencyStopped : Bool
  agents : List AgentRecord
  locks : List LockEntry
  waits : List WaitEdge
  deriving DecidableEq, Repr

inductive Request where
  | registerAgent (agentId : String) (allowAllWindows : Bool) (allowedWindows : List String)
  | assignWindow (agentId : String) (windowId : String)
  | unassignWindow (agentId : String) (windowId : String)
  | acquireResource (agentId : String) (resource : ResourceKind) (lockMode : LockMode)
  | registerWait (agentId : String) (resource : ResourceKind)
  | releaseResource (agentId : String) (resource : ResourceKind)
  | releaseAgent (agentId : String)
  | executeAction (agentId : String) (windowId : String) (requiresPhysicalInput : Bool)
  | handoffWindow (fromAgent : String) (toAgent : String) (windowId : String)
  | transitionAgent (agentId : String) (toStatus : AgentStatus)
  | emergencyStop (reason : String)
  | resetEmergencyStop
  | setMode (mode : OperationMode)
  deriving DecidableEq, Repr

inductive Decision where
  | accept (next : KernelState)
  | reject (reason : String)
  deriving DecidableEq, Repr

def KernelState.initial (mode : OperationMode := .strictIsolated) : KernelState :=
  { mode := mode, emergencyStopped := false, agents := [], locks := [], waits := [] }

def isForbiddenInStrict : ResourceKind → Bool
  | .clipboard => true
  | .foregroundFocus => true
  | .physicalInput => true
  | _ => false

def agentStatusActive : AgentStatus → Bool
  | .idle => true
  | .working => true
  | .paused => false
  | .pausedByHuman => false
  | .stopped => false
  | .emergencyStopped => false

def validStatusTransition (fromSt toSt : AgentStatus) : Bool :=
  match fromSt, toSt with
  | .idle, .idle => true
  | .idle, .working => true
  | .idle, .paused => true
  | .idle, .pausedByHuman => true
  | .idle, .stopped => true
  | .idle, .emergencyStopped => true
  | .working, .working => true
  | .working, .idle => true
  | .working, .paused => true
  | .working, .pausedByHuman => true
  | .working, .stopped => true
  | .working, .emergencyStopped => true
  | .paused, .paused => true
  | .paused, .idle => true
  | .paused, .stopped => true
  | .paused, .emergencyStopped => true
  | .pausedByHuman, .pausedByHuman => true
  | .pausedByHuman, .idle => true
  | .pausedByHuman, .paused => true
  | .pausedByHuman, .stopped => true
  | .pausedByHuman, .emergencyStopped => true
  | .stopped, .stopped => true
  | .stopped, .emergencyStopped => true
  | .emergencyStopped, .emergencyStopped => true
  | .emergencyStopped, .idle => true
  | .emergencyStopped, .paused => true
  | _, _ => false

def findAgent (agents : List AgentRecord) (agentId : String) : Option AgentRecord :=
  agents.find? (fun a => a.agentId == agentId)

def upsertAgent (agents : List AgentRecord) (entry : AgentRecord) : List AgentRecord :=
  entry :: agents.filter (fun a => a.agentId != entry.agentId)

def setAgentStatus (agents : List AgentRecord) (agentId : String) (st : AgentStatus) : List AgentRecord :=
  agents.map (fun a => if a.agentId == agentId then { a with status := st } else a)

def addAllowedWindow (agents : List AgentRecord) (agentId : String) (wid : String) : List AgentRecord :=
  agents.map (fun a =>
    if a.agentId == agentId then
      if a.allowedWindows.contains wid then a
      else { a with allowedWindows := wid :: a.allowedWindows }
    else a)

def agentPermittedForWindow (a : AgentRecord) (wid : String) : Bool :=
  a.allowAllWindows || a.allowedWindows.contains wid

def agentPermittedForResource (a : AgentRecord) : ResourceKind → Bool
  | .window wid => agentPermittedForWindow a wid
  | .uiElement wid _ => agentPermittedForWindow a wid
  | _ => true

def isAgentActive (s : KernelState) (agentId : String) : Bool :=
  match findAgent s.agents agentId with
  | some a => agentStatusActive a.status
  | none => false

def isAuthorizedForWindow (s : KernelState) (agentId : String) (wid : String) : Bool :=
  match findAgent s.agents agentId with
  | some a => agentPermittedForWindow a wid
  | none => false

def isAuthorizedForResource (s : KernelState) (agentId : String) (res : ResourceKind) : Bool :=
  match findAgent s.agents agentId with
  | some a => agentPermittedForResource a res
  | none => false

def removeLock (locks : List LockEntry) (r : ResourceKind) (agentId : String) : List LockEntry :=
  locks.filter (fun e => !(e.resource == r && e.holder == agentId))

def removeAgentLocks (locks : List LockEntry) (agentId : String) : List LockEntry :=
  locks.filter (fun e => e.holder != agentId)

def removeAgentWaits (waits : List WaitEdge) (agentId : String) : List WaitEdge :=
  waits.filter (fun w => w.waiter != agentId)

def hasExclusiveHolderOtherThan (locks : List LockEntry) (r : ResourceKind) (agentId : String) : Bool :=
  locks.any (fun e => e.resource == r && e.mode == .exclusiveWrite && e.holder != agentId)

def hasAnyHolderOtherThan (locks : List LockEntry) (r : ResourceKind) (agentId : String) : Bool :=
  locks.any (fun e => e.resource == r && e.holder != agentId)

def holdsResource (locks : List LockEntry) (r : ResourceKind) (agentId : String) : Bool :=
  locks.any (fun e => e.resource == r && e.holder == agentId)

def holdsExclusive (locks : List LockEntry) (r : ResourceKind) (agentId : String) : Bool :=
  locks.any (fun e => e.resource == r && e.holder == agentId && e.mode == .exclusiveWrite)

def holdersOtherThan (locks : List LockEntry) (r : ResourceKind) (agentId : String) : List String :=
  (locks.filter (fun e => e.resource == r && e.holder != agentId)).map (fun e => e.holder)

def waitTargetsOf (waits : List WaitEdge) (agentId : String) : List ResourceKind :=
  (waits.filter (fun w => w.waiter == agentId)).map (fun w => w.target)

def canReachAgent : Nat → List LockEntry → List WaitEdge → String → String → Bool
  | 0, _, _, cur, target => cur == target
  | fuel + 1, locks, waits, cur, target =>
    if cur == target then
      true
    else
      let nextResources := waitTargetsOf waits cur
      nextResources.any (fun res =>
        let nextHolders := holdersOtherThan locks res cur
        nextHolders.any (fun h => canReachAgent fuel locks waits h target))

def wouldCreateCycle (locks : List LockEntry) (waits : List WaitEdge) (requester : String) (target : ResourceKind) : Bool :=
  let directHolders := holdersOtherThan locks target requester
  directHolders.any (fun h => canReachAgent (waits.length + 1) locks waits h requester)

def step (s : KernelState) (req : Request) : Decision :=
  match req with
  | .setMode m =>
    .accept { s with mode := m }

  | .emergencyStop _reason =>
    let stoppedAgents := s.agents.map (fun a => { a with status := .emergencyStopped })
    .accept { s with emergencyStopped := true, agents := stoppedAgents, waits := [] }

  | .resetEmergencyStop =>
    let resetAgents := s.agents.map (fun a =>
      if a.status == .emergencyStopped then { a with status := .idle } else a)
    .accept { s with emergencyStopped := false, agents := resetAgents }

  | .registerAgent agentId allowAll allowed =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else
      let status :=
        match findAgent s.agents agentId with
        | some existing => existing.status
        | none => .idle
      let entry : AgentRecord := {
        agentId := agentId
        status := status
        allowedWindows := allowed
        allowAllWindows := allowAll
      }
      .accept { s with agents := upsertAgent s.agents entry }

  | .assignWindow agentId wid =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else
      match findAgent s.agents agentId with
      | none => .reject "agent_not_registered"
      | some a =>
        if !agentStatusActive a.status then
          .reject "agent_not_active"
        else if hasAnyHolderOtherThan s.locks (.window wid) agentId then
          .reject "window_already_locked"
        else
          let agents' := addAllowedWindow s.agents agentId wid
          let locks' :=
            { resource := .window wid, holder := agentId, mode := .exclusiveWrite }
              :: removeLock s.locks (.window wid) agentId
          .accept { s with agents := agents', locks := locks', waits := removeAgentWaits s.waits agentId }

  | .unassignWindow agentId wid =>
    let locks' := removeLock s.locks (.window wid) agentId
    let agents' := s.agents.map (fun a =>
      if a.agentId == agentId then
        { a with allowedWindows := a.allowedWindows.filter (fun w => w != wid) }
      else a)
    .accept { s with agents := agents', locks := locks' }

  | .acquireResource agentId res lm =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else if s.mode == .strictIsolated && isForbiddenInStrict res then
      .reject "strict_isolated_forbids_physical_resource"
    else
      match findAgent s.agents agentId with
      | none => .reject "agent_not_registered"
      | some a =>
        if !agentStatusActive a.status then
          .reject "agent_not_active"
        else if !agentPermittedForResource a res then
          .reject "unauthorized_resource"
        else if wouldCreateCycle s.locks s.waits agentId res then
          .reject "circular_resource_dependency"
        else
          match lm with
          | .sharedRead =>
            if hasExclusiveHolderOtherThan s.locks res agentId then
              .reject "resource_locked_exclusively"
            else if holdsExclusive s.locks res agentId then
              .accept { s with waits := removeAgentWaits s.waits agentId }
            else
              let locks' := { resource := res, holder := agentId, mode := .sharedRead } :: removeLock s.locks res agentId
              .accept { s with locks := locks', waits := removeAgentWaits s.waits agentId }
          | .exclusiveWrite =>
            if hasAnyHolderOtherThan s.locks res agentId then
              .reject "resource_locked_by_other"
            else
              let locks' := { resource := res, holder := agentId, mode := .exclusiveWrite } :: removeLock s.locks res agentId
              .accept { s with locks := locks', waits := removeAgentWaits s.waits agentId }

  | .registerWait agentId res =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else if wouldCreateCycle s.locks s.waits agentId res then
      .reject "circular_resource_dependency"
    else
      let waits' := { waiter := agentId, target := res } :: removeAgentWaits s.waits agentId
      .accept { s with waits := waits' }

  | .releaseResource agentId res =>
    .accept { s with locks := removeLock s.locks res agentId }

  | .releaseAgent agentId =>
    .accept {
      s with
      locks := removeAgentLocks s.locks agentId
      waits := removeAgentWaits s.waits agentId
    }

  | .executeAction agentId wid requiresPhysical =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else if s.mode == .strictIsolated && requiresPhysical then
      .reject "strict_isolated_forbids_physical_input"
    else
      match findAgent s.agents agentId with
      | none => .reject "agent_not_registered"
      | some a =>
        if !agentStatusActive a.status then
          .reject "agent_not_active"
        else if !agentPermittedForWindow a wid then
          .reject "unauthorized_window"
        else if !holdsResource s.locks (.window wid) agentId then
          .reject "resource_not_held"
        else
          let agents' := setAgentStatus s.agents agentId .working
          .accept { s with agents := agents' }

  | .handoffWindow fromAgent toAgent wid =>
    if s.emergencyStopped then
      .reject "emergency_stop_active"
    else if fromAgent == toAgent then
      .reject "handoff_same_agent"
    else
      match findAgent s.agents fromAgent, findAgent s.agents toAgent with
      | none, _ => .reject "from_agent_not_registered"
      | _, none => .reject "to_agent_not_registered"
      | some _fa, some ta =>
        if !agentStatusActive ta.status then
          .reject "to_agent_not_active"
        else if !holdsExclusive s.locks (.window wid) fromAgent then
          .reject "from_agent_does_not_hold_exclusive_window"
        else if hasAnyHolderOtherThan s.locks (.window wid) fromAgent then
          .reject "window_held_by_unexpected_other"
        else
          let agents' := addAllowedWindow s.agents toAgent wid
          let locks' :=
            { resource := .window wid, holder := toAgent, mode := .exclusiveWrite }
              :: removeLock s.locks (.window wid) fromAgent
          .accept {
            s with
            agents := agents'
            locks := locks'
            waits := removeAgentWaits s.waits toAgent
          }

  | .transitionAgent agentId toSt =>
    if s.emergencyStopped && toSt != .emergencyStopped && toSt != .stopped then
      .reject "emergency_stop_active"
    else
      match findAgent s.agents agentId with
      | none => .reject "agent_not_registered"
      | some a =>
        if !validStatusTransition a.status toSt then
          .reject "invalid_agent_transition"
        else
          .accept { s with agents := setAgentStatus s.agents agentId toSt }

end CrunchMouseKernel
