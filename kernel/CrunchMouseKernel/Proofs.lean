import CrunchMouseKernel.Model

namespace CrunchMouseKernel

/-- Core exclusivity invariant: no exclusive lock may coexist with any lock held by a different agent on the same resource. -/
def ExclusiveInvariant (locks : List LockEntry) : Prop :=
  ∀ e1 ∈ locks, ∀ e2 ∈ locks,
    e1.resource = e2.resource →
    e1.mode = .exclusiveWrite →
    e1.holder = e2.holder

private theorem exclusive_of_subset {l1 l2 : List LockEntry}
    (hsub : ∀ e, e ∈ l1 → e ∈ l2)
    (hinv : ExclusiveInvariant l2) : ExclusiveInvariant l1 := by
  intro e1 h1 e2 h2 hres hmode
  exact hinv e1 (hsub e1 h1) e2 (hsub e2 h2) hres hmode

private theorem removeLock_subset (locks : List LockEntry) (r : ResourceKind) (a : String) :
    ∀ e, e ∈ removeLock locks r a → e ∈ locks := by
  intro e he
  unfold removeLock at he
  exact (List.mem_filter.mp he).1

private theorem removeAgentLocks_subset (locks : List LockEntry) (a : String) :
    ∀ e, e ∈ removeAgentLocks locks a → e ∈ locks := by
  intro e he
  unfold removeAgentLocks at he
  exact (List.mem_filter.mp he).1

private theorem no_other_holder_of_hasAny_false {locks : List LockEntry} {r : ResourceKind} {a : String}
    (h : hasAnyHolderOtherThan locks r a = false) :
    ∀ e ∈ locks, e.resource = r → e.holder = a := by
  intro e he hres
  unfold hasAnyHolderOtherThan at h
  have hall := List.any_eq_false.mp h e he
  by_cases heq : e.holder = a
  · exact heq
  · exfalso
    have : ((e.resource == r) && (e.holder != a)) = true := by
      simp [hres, bne_iff_ne, heq]
    exact hall this

private theorem no_other_exclusive_of_hasExcl_false {locks : List LockEntry} {r : ResourceKind} {a : String}
    (h : hasExclusiveHolderOtherThan locks r a = false) :
    ∀ e ∈ locks, e.resource = r → e.mode = .exclusiveWrite → e.holder = a := by
  intro e he hres hmode
  unfold hasExclusiveHolderOtherThan at h
  have hall := List.any_eq_false.mp h e he
  by_cases heq : e.holder = a
  · exact heq
  · exfalso
    have : ((e.resource == r) && (e.mode == .exclusiveWrite) && (e.holder != a)) = true := by
      simp [hres, hmode, bne_iff_ne, heq]
    exact hall this

private theorem not_mem_removeLock_same {locks : List LockEntry} {r : ResourceKind} {a : String}
    {e : LockEntry} (he : e ∈ removeLock locks r a) (hres : e.resource = r) (hhold : e.holder = a) :
    False := by
  unfold removeLock at he
  have hp := (List.mem_filter.mp he).2
  simp [hres, hhold] at hp

private theorem insert_exclusive_preserves {locks : List LockEntry} {r : ResourceKind} {a : String}
    (hinv : ExclusiveInvariant locks)
    (hno : hasAnyHolderOtherThan locks r a = false) :
    ExclusiveInvariant ({ resource := r, holder := a, mode := .exclusiveWrite } :: removeLock locks r a) := by
  intro e1 h1 e2 h2 hres hmode
  cases h1 with
  | head =>
    cases h2 with
    | head => rfl
    | tail _ h2' =>
      have hin := removeLock_subset locks r a e2 h2'
      have hhold := no_other_holder_of_hasAny_false hno e2 hin hres.symm
      exact False.elim (not_mem_removeLock_same h2' hres.symm hhold)
  | tail _ h1' =>
    cases h2 with
    | head =>
      have hin := removeLock_subset locks r a e1 h1'
      have hhold := no_other_holder_of_hasAny_false hno e1 hin hres
      exact False.elim (not_mem_removeLock_same h1' hres hhold)
    | tail _ h2' =>
      exact hinv e1 (removeLock_subset locks r a e1 h1') e2 (removeLock_subset locks r a e2 h2') hres hmode

private theorem insert_shared_preserves {locks : List LockEntry} {r : ResourceKind} {a : String}
    (hinv : ExclusiveInvariant locks)
    (hno : hasExclusiveHolderOtherThan locks r a = false) :
    ExclusiveInvariant ({ resource := r, holder := a, mode := .sharedRead } :: removeLock locks r a) := by
  intro e1 h1 e2 h2 hres hmode
  cases h1 with
  | head =>
    cases hmode
  | tail _ h1' =>
    cases h2 with
    | head =>
      have hin := removeLock_subset locks r a e1 h1'
      have hhold := no_other_exclusive_of_hasExcl_false hno e1 hin hres hmode
      exact False.elim (not_mem_removeLock_same h1' hres hhold)
    | tail _ h2' =>
      exact hinv e1 (removeLock_subset locks r a e1 h1') e2 (removeLock_subset locks r a e2 h2') hres hmode

private theorem handoff_insert_preserves {locks : List LockEntry} {r : ResourceKind} {fromA toA : String}
    (hinv : ExclusiveInvariant locks)
    (hno : hasAnyHolderOtherThan locks r fromA = false) :
    ExclusiveInvariant ({ resource := r, holder := toA, mode := .exclusiveWrite } :: removeLock locks r fromA) := by
  intro e1 h1 e2 h2 hres hmode
  cases h1 with
  | head =>
    cases h2 with
    | head => rfl
    | tail _ h2' =>
      have hin := removeLock_subset locks r fromA e2 h2'
      have hhold := no_other_holder_of_hasAny_false hno e2 hin hres.symm
      exact False.elim (not_mem_removeLock_same h2' hres.symm hhold)
  | tail _ h1' =>
    cases h2 with
    | head =>
      have hin := removeLock_subset locks r fromA e1 h1'
      have hhold := no_other_holder_of_hasAny_false hno e1 hin hres
      exact False.elim (not_mem_removeLock_same h1' hres hhold)
    | tail _ h2' =>
      exact hinv e1 (removeLock_subset locks r fromA e1 h1') e2 (removeLock_subset locks r fromA e2 h2') hres hmode

/-- Theorem 1 (FR-020): No accepted transition ever allows two distinct agents to hold an exclusive resource simultaneously. -/
theorem no_double_exclusive_acquire (s s' : KernelState) (req : Request)
    (hinv : ExclusiveInvariant s.locks)
    (hstep : step s req = .accept s') :
    ExclusiveInvariant s'.locks := by
  cases req with
  | setMode m =>
    dsimp only [step] at hstep; cases hstep; exact hinv
  | emergencyStop reason =>
    dsimp only [step] at hstep; cases hstep; exact hinv
  | resetEmergencyStop =>
    dsimp only [step] at hstep; cases hstep; exact hinv
  | registerAgent aid allowAll allowed =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · cases hstep; exact hinv
  | assignWindow aid wid =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep
          · cases hstep
          · rename_i hno
            cases hstep
            have hno_false : hasAnyHolderOtherThan s.locks (.window wid) aid = false := by
              cases hb : hasAnyHolderOtherThan s.locks (.window wid) aid <;> simp_all
            exact insert_exclusive_preserves hinv hno_false
  | unassignWindow aid wid =>
    dsimp only [step] at hstep; cases hstep
    exact exclusive_of_subset (removeLock_subset s.locks (.window wid) aid) hinv
  | acquireResource aid res lm =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep
          · cases hstep
          · split at hstep
            · cases hstep
            · split at hstep
              · cases hstep
              · cases lm with
                | sharedRead =>
                  dsimp only at hstep
                  split at hstep
                  · cases hstep
                  · rename_i hno
                    split at hstep
                    · cases hstep; exact hinv
                    · cases hstep
                      have hno_false : hasExclusiveHolderOtherThan s.locks res aid = false := by
                        cases hb : hasExclusiveHolderOtherThan s.locks res aid <;> simp_all
                      exact insert_shared_preserves hinv hno_false
                | exclusiveWrite =>
                  dsimp only at hstep
                  split at hstep
                  · cases hstep
                  · rename_i hno
                    cases hstep
                    have hno_false : hasAnyHolderOtherThan s.locks res aid = false := by
                      cases hb : hasAnyHolderOtherThan s.locks res aid <;> simp_all
                    exact insert_exclusive_preserves hinv hno_false
  | registerWait aid res =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · cases hstep; exact hinv
  | releaseResource aid res =>
    dsimp only [step] at hstep; cases hstep
    exact exclusive_of_subset (removeLock_subset s.locks res aid) hinv
  | releaseAgent aid =>
    dsimp only [step] at hstep; cases hstep
    exact exclusive_of_subset (removeAgentLocks_subset s.locks aid) hinv
  | executeAction aid wid phys =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep
          · cases hstep
          · split at hstep
            · cases hstep
            · split at hstep
              · cases hstep
              · cases hstep; exact hinv
  | handoffWindow fromA toA wid =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · cases hstep
        · split at hstep
          · cases hstep
          · split at hstep
            · cases hstep
            · split at hstep
              · cases hstep
              · rename_i hno
                cases hstep
                have hno_false : hasAnyHolderOtherThan s.locks (.window wid) fromA = false := by
                  cases hb : hasAnyHolderOtherThan s.locks (.window wid) fromA <;> simp_all
                exact handoff_insert_preserves hinv hno_false
  | transitionAgent aid toSt =>
    dsimp only [step] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · cases hstep; exact hinv

/-- Theorem 2a (FR-020): An agent lacking permission for a window can never execute an action on it. -/
theorem unauthorized_execute_rejected (s : KernelState) (agentId wid : String) (phys : Bool)
    (hunauth : isAuthorizedForWindow s agentId wid = false) :
    ∀ s', step s (.executeAction agentId wid phys) ≠ .accept s' := by
  intro s' hstep
  unfold isAuthorizedForWindow at hunauth
  dsimp only [step] at hstep
  cases hf : findAgent s.agents agentId with
  | none =>
    simp [hf] at hstep
    split at hstep
    · cases hstep
    · split at hstep <;> cases hstep
  | some a =>
    simp [hf] at hunauth
    simp [hf, hunauth] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep <;> cases hstep

/-- Theorem 2b (FR-020): An agent lacking permission for a resource can never acquire it. -/
theorem unauthorized_acquire_rejected (s : KernelState) (agentId : String) (res : ResourceKind) (lm : LockMode)
    (hunauth : isAuthorizedForResource s agentId res = false) :
    ∀ s', step s (.acquireResource agentId res lm) ≠ .accept s' := by
  intro s' hstep
  unfold isAuthorizedForResource at hunauth
  dsimp only [step] at hstep
  cases hf : findAgent s.agents agentId with
  | none =>
    simp [hf] at hstep
    split at hstep
    · cases hstep
    · split at hstep <;> cases hstep
  | some a =>
    simp [hf] at hunauth
    simp [hf, hunauth] at hstep
    split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep <;> cases hstep

/-- Theorem 3a (FR-020): Registering a wait edge that introduces a cycle in the wait-for graph is always rejected. -/
theorem acyclic_wait_graph_register (s : KernelState) (agentId : String) (res : ResourceKind)
    (hcyc : wouldCreateCycle s.locks s.waits agentId res = true) :
    ∀ s', step s (.registerWait agentId res) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  simp [hcyc] at hstep
  split at hstep <;> cases hstep

/-- Theorem 3b (FR-020): Acquiring a resource that introduces a circular wait dependency is always rejected. -/
theorem acyclic_wait_graph_acquire (s : KernelState) (agentId : String) (res : ResourceKind) (lm : LockMode)
    (hcyc : wouldCreateCycle s.locks s.waits agentId res = true) :
    ∀ s', step s (.acquireResource agentId res lm) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  simp [hcyc] at hstep
  split at hstep
  · cases hstep
  · split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep <;> cases hstep

/-- Theorem 4a (FR-020): Stopped, paused, human-paused, or emergency-stopped agents are never accepted for action execution. -/
theorem stopped_agent_execute_rejected (s : KernelState) (agentId wid : String) (phys : Bool)
    (hstopped : s.emergencyStopped = true ∨ isAgentActive s agentId = false) :
    ∀ s', step s (.executeAction agentId wid phys) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  cases hstopped with
  | inl hemg =>
    simp [hemg] at hstep
  | inr hinact =>
    unfold isAgentActive at hinact
    cases hf : findAgent s.agents agentId with
    | none =>
      simp [hf] at hstep
      split at hstep
      · cases hstep
      · split at hstep <;> cases hstep
    | some a =>
      simp [hf] at hinact
      simp [hf, hinact] at hstep
      split at hstep
      · cases hstep
      · split at hstep <;> cases hstep

/-- Theorem 4b (FR-020): Stopped, paused, human-paused, or emergency-stopped agents are never accepted for resource acquisition. -/
theorem stopped_agent_acquire_rejected (s : KernelState) (agentId : String) (res : ResourceKind) (lm : LockMode)
    (hstopped : s.emergencyStopped = true ∨ isAgentActive s agentId = false) :
    ∀ s', step s (.acquireResource agentId res lm) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  cases hstopped with
  | inl hemg =>
    simp [hemg] at hstep
  | inr hinact =>
    unfold isAgentActive at hinact
    cases hf : findAgent s.agents agentId with
    | none =>
      simp [hf] at hstep
      split at hstep
      · cases hstep
      · split at hstep <;> cases hstep
    | some a =>
      simp [hf] at hinact
      simp [hf, hinact] at hstep
      split at hstep
      · cases hstep
      · split at hstep <;> cases hstep

/-- Theorem 5a (FR-020): Operations using a window resource not currently held by the agent are always rejected. -/
theorem released_resource_rejected (s : KernelState) (agentId wid : String) (phys : Bool)
    (hnotheld : holdsResource s.locks (.window wid) agentId = false) :
    ∀ s', step s (.executeAction agentId wid phys) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  simp [hnotheld] at hstep
  split at hstep
  · cases hstep
  · split at hstep
    · cases hstep
    · split at hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep <;> cases hstep

/-- Theorem 5b (FR-020): Immediately after releasing a window resource, using that window is provably rejected. -/
theorem execute_after_release_rejected (s s1 : KernelState) (agentId wid : String) (phys : Bool)
    (hrel : step s (.releaseResource agentId (.window wid)) = .accept s1) :
    ∀ s2, step s1 (.executeAction agentId wid phys) ≠ .accept s2 := by
  dsimp only [step] at hrel
  cases hrel
  apply released_resource_rejected
  unfold holdsResource removeLock
  apply List.any_eq_false.mpr
  intro e he
  have hf := (List.mem_filter.mp he).2
  intro hboth
  simp [hboth] at hf

/-- Theorem 6a (FR-020): In STRICT_ISOLATED mode, acquiring PhysicalInput, ForegroundFocus, or Clipboard is always rejected. -/
theorem strict_isolated_no_physical_input (s : KernelState) (agentId : String) (res : ResourceKind) (lm : LockMode)
    (hmode : s.mode = .strictIsolated)
    (hforb : isForbiddenInStrict res = true) :
    ∀ s', step s (.acquireResource agentId res lm) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  simp [hmode, hforb] at hstep
  split at hstep <;> cases hstep

/-- Theorem 6b (FR-020): In STRICT_ISOLATED mode, actions requiring physical input are always rejected. -/
theorem strict_isolated_no_physical_action (s : KernelState) (agentId wid : String)
    (hmode : s.mode = .strictIsolated) :
    ∀ s', step s (.executeAction agentId wid true) ≠ .accept s' := by
  intro s' hstep
  dsimp only [step] at hstep
  simp [hmode] at hstep
  split at hstep <;> cases hstep

/-- Theorem 7a (FR-020): Every accepted agent status transition obeys `validStatusTransition`. -/
theorem valid_agent_transition (s s' : KernelState) (agentId : String) (toSt : AgentStatus)
    (hstep : step s (.transitionAgent agentId toSt) = .accept s') :
    ∃ a, findAgent s.agents agentId = some a ∧ validStatusTransition a.status toSt = true := by
  dsimp only [step] at hstep
  split at hstep
  · cases hstep
  · cases hf : findAgent s.agents agentId with
    | none => simp [hf] at hstep
    | some a =>
      simp [hf] at hstep
      split at hstep
      · cases hstep
      · rename_i hval
        have htrue : validStatusTransition a.status toSt = true := by
          cases hb : validStatusTransition a.status toSt <;> simp_all
        exact ⟨a, rfl, htrue⟩

/-- Theorem 7b (FR-020): Atomic handoff transfers exclusive ownership cleanly from `fromA` to `toA` with zero overlap. -/
theorem atomic_handoff_preserves_single_owner (s s' : KernelState) (fromA toA wid : String)
    (hinv : ExclusiveInvariant s.locks)
    (hstep : step s (.handoffWindow fromA toA wid) = .accept s') :
    fromA ≠ toA ∧
    holdsResource s'.locks (.window wid) fromA = false ∧
    holdsExclusive s'.locks (.window wid) toA = true ∧
    ExclusiveInvariant s'.locks := by
  have hinv' := no_double_exclusive_acquire s s' (.handoffWindow fromA toA wid) hinv hstep
  dsimp only [step] at hstep
  split at hstep
  · cases hstep
  · split at hstep
    · cases hstep
    · rename_i hneq_bool
      have hneq : fromA ≠ toA := by
        intro heq; simp [heq] at hneq_bool
      split at hstep
      · cases hstep
      · cases hstep
      · split at hstep
        · cases hstep
        · split at hstep
          · cases hstep
          · split at hstep
            · cases hstep
            · cases hstep
              refine ⟨hneq, ?_, ?_, hinv'⟩
              · unfold holdsResource removeLock
                apply List.any_eq_false.mpr
                intro e he
                cases he with
                | head =>
                  intro h
                  have : toA = fromA := by simpa using h
                  exact hneq this.symm
                | tail _ htail =>
                  have hf := (List.mem_filter.mp htail).2
                  intro h
                  simp [h] at hf
              · unfold holdsExclusive
                simp
end CrunchMouseKernel
