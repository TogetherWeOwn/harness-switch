export const title = "harness-switch process lifecycle";

export const colors = {
  setup: "blue",
  running: "teal",
  teardown: "orange",
  done: "purple",
  dead: "pink",
};

export function group(v) {
  if (v.wrapper === "init" || v.wrapper === "opening_pidfd") return "setup";
  if (v.wrapper === "running") return "running";
  if (v.wrapper === "exited") return "done";
  if (v.wrapper === "dead") return "dead";
  return "teardown";
}

export function state(v) {
  if (v.foreignSignalled) {
    return `Foreign process signalled by ${v.foreignSignalBy}`;
  }
  if (v.wrapper === "dead") {
    if (v.cli === "alive") {
      if (v.watcher === "armed" && v.watcherPipeMsg === "pid") {
        return "Wrapper killed, watcher killing CLI";
      }
      if (v.watcher === "wait_pid" && v.watcherPipeMsg === "pid") {
        return "Wrapper killed, watcher reading PID";
      }
      return "Wrapper killed, CLI orphaned";
    }
    if (v.cli === "pre_exec") {
      return "Wrapper killed before CLI exec";
    }
    if (v.watcher === "armed" && v.watcherPipeMsg === "pid" && v.pidOwner === "foreign") {
      return "Wrapper killed, watcher armed on reused PID";
    }
    return "Wrapper killed, CLI ended";
  }
  if (v.wrapper === "exited") {
    return "Wrapper exited cleanly";
  }
  if (v.wrapper === "init") {
    return v.sigchldIgnored ? "Start (SIGCHLD ignored)" : "Start";
  }
  if (v.wrapper === "opening_pidfd") {
    if (v.pidOwner === "foreign") return "Opening pidfd on reused PID";
    return "Opening pidfd";
  }
  if (v.wrapper === "running") {
    if (v.cli === "pre_exec") return "CLI starting";
    if (v.cli === "alive") return "CLI running";
    if (v.pidOwner === "foreign") return "CLI gone, PID reused while running";
    if (v.grandchildHoldsStdout) return "CLI ended, grandchild holds stdout";
    return "CLI ended, wrapper reading";
  }
  if (v.wrapper === "stopping_trywait") {
    return v.pidOwner === "foreign"
      ? "Stopping CLI after PID reuse"
      : "Stopping CLI";
  }
  if (v.wrapper === "taking_stop") {
    return v.cli === "alive" ? "CLI stopped or went on" : "CLI ended after its stop was seen";
  }
  if (v.wrapper === "wait_unreaped" || v.wrapper === "releasing" || v.wrapper === "clearing") {
    return v.pidOwner === "foreign"
      ? "Releasing handles on reused PID"
      : "Releasing handles before reap";
  }
  if (v.wrapper === "reaping") {
    return "Reaping CLI";
  }
  if (v.wrapper === "post_reap") {
    if (v.pidOwner === "foreign" && (v.targetSet || v.watcher === "armed" || (v.fwdPc === "loaded" && v.fwdLoadedKind !== "cli"))) {
      return "Post-reap with live handle on reused PID";
    }
    if (v.pidOwner === "foreign" && v.fwdPc === "loaded" && v.fwdLoadedKind === "cli") {
      return "Post-reap (stale pidfd, safe)";
    }
    return "Post-reap cleanup";
  }
  return `${v.wrapper} / ${v.cli}`;
}

export function step(action, from, to) {
  switch (action) {
    case "WrapperSpawn":
      return "wrapper spawns CLI";
    case "WrapperOpenPidfdOk":
      if (to.pidfdTarget === "disarmed") return "pidfd_open sees ESRCH and disarms";
      if (to.pidfdTarget === "foreign") return "pidfd_open binds to reused foreign PID";
      return "wrapper opens pidfd";
    case "WrapperOpenPidfdFail":
      return "pidfd_open fails, falls back to lock";
    case "CliSetPdeathsig":
      return "CLI arms PR_SET_PDEATHSIG";
    case "CliCheckParentAndExec":
      return to.cli === "alive" ? "CLI verifies parent and execs" : "parent gone, shim exits";
    case "CliTellWatcherAndExec":
      return "CLI sends PID to watcher and execs";
    case "CliDieInPreExec":
      return "CLI dies before exec";
    case "CliSpawnGrandchild":
      return "CLI spawns grandchild holding stdout";
    case "GrandchildExit":
      return "grandchild closes stdout";
    case "CliExit":
      return to.cli === "reaped" ? "CLI exits and auto-reaps" : "CLI exits (zombie)";
    case "KernelReusePid":
      return "kernel reuses PID for unrelated process";
    case "CallerSendTermSignal":
      return "caller sends termination signal";
    case "CallerSigkillWrapper":
      return "caller sends SIGKILL to wrapper";
    case "WatcherReadPid":
      return "watcher reads CLI PID";
    case "WatcherReadEnded":
      return "watcher reads ended and exits";
    case "WatcherPipeEofBeforePid":
      return "watcher sees EOF before PID and exits";
    case "WatcherFireKill":
      return to.foreignSignalled ? "watcher kills unrelated process" : "watcher kills CLI";
    case "FollowDisarmOnCliExit":
      return "follow thread disarms watcher on CLI exit";
    case "FollowGiveUpEarly":
      return "follow thread gives up after kevent errors";
    case "FwdLoadTarget":
      return "forwarder loads target";
    case "FwdSendLoaded":
      if (to.foreignSignalled) return "forwarder signals unrelated process";
      return "forwarder signals CLI";
    case "FwdSendPidfdLocked":
      if (to.foreignSignalled) return "forwarder signals unrelated process";
      if (from.pidfdTarget === "cli" && from.cli === "reaped") return "pidfd_send_signal returns ESRCH (foreign untouched)";
      return "forwarder signals CLI via pidfd";
    case "FwdSendLocked":
      return to.foreignSignalled ? "forwarder signals unrelated process" : "forwarder signals CLI under lock";
    case "WrapperBeginExit":
      return "wrapper finishes stdout loop";
    case "WrapperReleaseWatcher":
      return "wrapper releases watcher";
    case "WrapperSeeStop":
      return "wrapper sees that the CLI stopped or went on";
    case "WrapperTakeStop":
      return to.cli !== from.cli ? "wait for the stop reaps the ended CLI" : "wrapper takes the news of the stop";
    case "WrapperWaitUnreapedOk":
      return "wrapper waits unreaped";
    case "WrapperWaitUnreapedFail":
      return "unreaped wait fails, fallback reap";
    case "WrapperClearTarget":
      return "wrapper clears forwarder target";
    case "WrapperReap":
      return "wrapper reaps CLI";
    case "WrapperPostReapRelease":
      return "wrapper releases watcher after reap";
    case "WrapperStartTerminate":
      return "wrapper starts terminating CLI";
    case "WrapperTerminateSendRaw":
      return to.foreignSignalled ? "terminate signals unrelated process" : "terminate signals CLI";
    case "WrapperSwitchRespawn":
      return "wrapper switches to next account";
    case "WrapperExit":
      return "wrapper exits";
    case "WrapperMeetWitness":
      return "wrapper tells the witness the CLI's PID";
    case "WitnessOpenPidfdOk":
      if (to.witnessTarget === "foreign") return "witness binds to reused foreign PID";
      return "witness opens pidfd";
    case "WitnessOpenPidfdFail":
      return "witness gets no pidfd and only counts";
    case "WitnessBeginLook":
      return "witness sees wrapper and CLI apart";
    case "WitnessSignal":
      return to.foreignSignalled ? "witness signals unrelated process" : "witness stops or continues CLI";
    case "WrapperEndWitness":
      return "wrapper ends the witness";
    case "WitnessEof":
      return "witness sees EOF and exits";
    case "Done":
      return "done";
    default:
      return action;
  }
}
