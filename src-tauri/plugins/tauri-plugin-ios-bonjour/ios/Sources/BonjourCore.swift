// Pure Foundation core for Corvux's iOS Bonjour browse/session logic.
//
// Kept free of Tauri, UIKit, Network, and dnssd imports so synthetic unit
// tests can compile and run directly on macOS with no simulator or device.
//
// Responsibilities:
//   - Bound live browse results to 64 and TXT records to 1 KiB (and <= 16
//     keys, <= 255 bytes per `key=value` entry, <= 255 bytes per instance).
//   - Ignore results with missing or empty TXT without consuming a slot or
//     evicting an existing live entry.
//   - Coalesce bursts per instance within a 250 ms window.
//   - Split every flush so no batch exceeds Rust's byte or event limits.
//   - Re-state what the browser still holds every 30 s, a bounded window at a
//     time, so a sighting Rust dropped or a newcomer past the cap arrives.
//   - Tell Rust when a foreground refresh restarted the browser.
//   - Tag every session with a monotonic generation and drop all callbacks
//     (results, state errors, and flush timers) from stopped/replaced ones.
//   - Emit `permissionDenied` ONLY from confirmed `kDNSServiceErr_PolicyDenied`
//     (-65570), never from an empty browse list or other DNS errors.
//   - Decide whether a foreground event may refresh an active registration
//     without creating duplicates or resurrecting deregistered/failed adverts.
//
// No trust, pairing, or address-filtering decision lives here — Rust owns all
// of that when I03 wires events into `decode_lan_txt` and `remember_peer`.

import Foundation

public enum BonjourBounds {
  public static let maxLiveResults = 64
  public static let maxTxtBytes = 1024
  public static let maxTxtKeys = 16
  public static let maxTxtEntryBytes = 255
  public static let maxInstanceBytes = 255
  public static let maxAlertsPerSession = 8
  public static let coalesceInterval: TimeInterval = 0.25
  // NWBrowser reports an addition once and then stays quiet. Rust's address
  // hint lives 120 s and it re-announces an unchanged peer every 60 s, so the
  // period must stay below that difference.
  public static let resyncInterval: TimeInterval = 30
  /// Most records re-stated per period. A larger LAN takes turns.
  public static let maxResyncRecords = 256
  // Both stay under Rust's limits (`native.rs`: 96 KiB and 128 events).
  public static let maxBatchEvents = 64
  public static let maxBatchBytes = 64 * 1024
  // Apple `kDNSServiceErr_PolicyDenied` (DNSServiceErrorType, iOS 14.5+).
  // Kept as a literal here so BonjourCore stays free of `dnssd`;
  // IosBonjourPlugin asserts equality at compile/runtime against dnssd.
  public static let policyDeniedCode: Int32 = -65570
}

public struct BonjourRawRecord: Equatable {
  public let instance: String
  public let txt: [String: String]?
  public let rawByteCount: Int?

  public init(instance: String, txt: [String: String]?, rawByteCount: Int? = nil) {
    self.instance = instance
    self.txt = txt
    self.rawByteCount = rawByteCount
  }
}

public enum BonjourChange: Equatable {
  case added(BonjourRawRecord)
  case changed(BonjourRawRecord)
  case removed(instance: String)
}

public enum BonjourBrowseState: Equatable {
  case ready
  case waitingDNS(code: Int32, message: String)
  case failedDNS(code: Int32, message: String)
  case error(code: Int32, message: String)
}

/// Wire shape sent over Tauri's backend-only `Channel` to Rust.
/// Field names match `plugins/tauri-plugin-ios-bonjour/src/models.rs`.
public struct BonjourEvent: Encodable, Equatable {
  public let kind: String
  public let instance: String?
  public let txt: [String: String]?
  public let source: String?
  public let code: Int32?
  public let message: String?

  public static func found(instance: String, txt: [String: String]) -> BonjourEvent {
    BonjourEvent(
      kind: "found",
      instance: instance,
      txt: txt,
      source: nil,
      code: nil,
      message: nil
    )
  }

  public static func lost(instance: String) -> BonjourEvent {
    BonjourEvent(
      kind: "lost",
      instance: instance,
      txt: nil,
      source: nil,
      code: nil,
      message: nil
    )
  }

  public static func permissionDenied(source: String, code: Int32, message: String) -> BonjourEvent {
    BonjourEvent(
      kind: "permissionDenied",
      instance: nil,
      txt: nil,
      source: source,
      code: code,
      message: message
    )
  }

  public static func browseError(code: Int32, message: String) -> BonjourEvent {
    BonjourEvent(
      kind: "browseError",
      instance: nil,
      txt: nil,
      source: "browse",
      code: code,
      message: message
    )
  }

  public static func browseRestarted() -> BonjourEvent {
    BonjourEvent(
      kind: "browseRestarted",
      instance: nil,
      txt: nil,
      source: "browse",
      code: nil,
      message: nil
    )
  }

  public static func registrationStopped(instance: String) -> BonjourEvent {
    BonjourEvent(
      kind: "registrationStopped",
      instance: instance,
      txt: nil,
      source: "register",
      code: nil,
      message: nil
    )
  }
}

public struct BonjourBatch: Encodable, Equatable {
  public let session: UInt64
  public let events: [BonjourEvent]

  public init(session: UInt64, events: [BonjourEvent]) {
    self.session = session
    self.events = events
  }
}

public protocol BonjourCancellable: AnyObject {
  func cancel()
}

public protocol BonjourBrowserHandle: AnyObject {
  func cancel()
  /// The names of everything the browser holds right now.
  func currentInstances() -> [String]
  /// The records of the named instances, TXT and all. Only these are
  /// converted, so a crowded network costs names, not records.
  func currentRecords(for instances: Set<String>) -> [BonjourRawRecord]
}

public protocol BonjourScheduler {
  @discardableResult
  func schedule(after delay: TimeInterval, _ work: @escaping () -> Void) -> BonjourCancellable
}

public protocol BonjourBrowserFactory {
  func startBrowser(
    onState: @escaping (BonjourBrowseState) -> Void,
    onChanges: @escaping ([BonjourChange]) -> Void
  ) -> BonjourBrowserHandle
}

/// What Rust must be told when a registration failed. With no caller waiting
/// (a foreground re-publish, or a live advert the system gave up on) Rust
/// still believes the advert is up, so it has to hear that it stopped.
public func registrationFailureEvents(
  instance: String, code: Int32, message: String, callerWaiting: Bool
) -> [BonjourEvent] {
  var events: [BonjourEvent] = []
  if code == BonjourBounds.policyDeniedCode {
    events.append(.permissionDenied(source: "register", code: code, message: message))
  }
  if !callerWaiting {
    events.append(.registrationStopped(instance: instance))
  }
  return events
}

/// Validates and bounds one discovered record. Returns the dictionary if it
/// may enter the session cache, or `nil` if missing/empty/oversized.
public func validateBonjourRecord(_ record: BonjourRawRecord) -> [String: String]? {
  let instanceBytes = record.instance.utf8.count
  guard instanceBytes > 0, instanceBytes <= BonjourBounds.maxInstanceBytes else {
    return nil
  }
  guard let txt = record.txt, !txt.isEmpty else {
    return nil
  }
  guard txt.count <= BonjourBounds.maxTxtKeys else {
    return nil
  }
  if let raw = record.rawByteCount, raw > BonjourBounds.maxTxtBytes {
    return nil
  }
  var totalBytes = 0
  for (key, value) in txt {
    let entryBytes = key.utf8.count + 1 + value.utf8.count
    guard entryBytes <= BonjourBounds.maxTxtEntryBytes else {
      return nil
    }
    totalBytes += entryBytes
    guard totalBytes <= BonjourBounds.maxTxtBytes else {
      return nil
    }
  }
  return txt
}

/// Decides whether an automatic foreground notification should re-publish the
/// active advert. Never resurrects deregistered/failed adverts, and never
/// interrupts an in-flight `register` waiting on mDNSResponder.
public func shouldRefreshAdvertOnForeground(
  hasActiveAdvert: Bool,
  hasLiveService: Bool,
  hasPendingRegister: Bool
) -> Bool {
  hasActiveAdvert && hasLiveService && !hasPendingRegister
}

private enum PendingChange: Equatable {
  case found([String: String])
  case lost
}

private struct AlertKey: Hashable {
  let kind: String
  let source: String?
  let code: Int32?
}

/// Single-threaded (main queue) controller for the ONE native browse session.
public final class BonjourBrowseController {
  private let factory: BonjourBrowserFactory
  private let scheduler: BonjourScheduler
  private let coalesceInterval: TimeInterval
  private let emit: (BonjourBatch) -> Void

  private var browser: BonjourBrowserHandle?
  private var flushTimer: BonjourCancellable?
  private var resyncTimer: BonjourCancellable?
  /// The last untracked name re-stated; the next window starts after it. A
  /// name, not an index: the set it walks changes between periods.
  private var resyncAfter = ""
  /// False after the browser reported an error: what it holds may be stale.
  private var browserHealthy = true
  private var session: UInt64 = 0
  // Engine/owner generation returned to Rust from `start()`. Bumped on
  // `start()` and `stop()` (roost switch / shutdown), NOT on `refresh()`, so
  // automatic foreground restarts keep Rust accepting events while the
  // internal `session` still cancels stale browser handles and flush timers.
  public private(set) var ownerSession: UInt64 = 0
  public private(set) var isRunning = false

  /// Currently tracked instances (capped at `BonjourBounds.maxLiveResults`).
  public private(set) var liveResults: [String: [String: String]] = [:]
  /// Subset of `liveResults` already emitted to Rust, so add+remove inside a
  /// single coalesce window produces no phantom `lost` event.
  private var emittedInstances: Set<String> = []
  /// Pending changes coalesced per instance name; preserved in insertion order
  /// on flush via deterministic sorting.
  private var pendingChanges: [String: PendingChange] = [:]
  private var emittedAlerts: Set<AlertKey> = []

  public init(
    factory: BonjourBrowserFactory,
    scheduler: BonjourScheduler,
    coalesceInterval: TimeInterval = BonjourBounds.coalesceInterval,
    emit: @escaping (BonjourBatch) -> Void
  ) {
    self.factory = factory
    self.scheduler = scheduler
    self.coalesceInterval = coalesceInterval
    self.emit = emit
  }

  public var currentSession: UInt64 { session }

  /// Starts browsing, replacing any prior browser so only one is ever active.
  /// Returns the owner generation stamped on emitted batches; foreground
  /// `refresh()` preserves this value while bumping the internal `session`.
  @discardableResult
  public func start() -> UInt64 {
    ownerSession &+= 1
    restartBrowser()
    return ownerSession
  }

  /// Stops browsing immediately and invalidates every in-flight callback,
  /// pending flush timer, and owner session.
  public func stop() {
    isRunning = false
    // Bump both generations BEFORE cancelling so even a synchronous cancel
    // callback is dropped and any later batch from this owner is rejected.
    session &+= 1
    ownerSession &+= 1
    tearDownSession()
  }

  /// Foreground refresh: restarts the browser ONLY if already running. Never
  /// starts browsing on its own, never leaves two browsers alive, and keeps
  /// `ownerSession` intact so Rust continues accepting refreshed events.
  @discardableResult
  public func refresh() -> Bool {
    guard isRunning else { return false }
    restartBrowser()
    // Before any result of the new browser (its callbacks are queued on main),
    // so Rust accepts an unchanged peer at once.
    emit(BonjourBatch(session: ownerSession, events: [.browseRestarted()]))
    return true
  }

  private func restartBrowser() {
    // Bump internal session BEFORE cancelling the old browser so even a
    // synchronous cancellation callback from the old handle is dropped.
    session &+= 1
    let activeSession = session
    tearDownSession()
    isRunning = true
    browserHealthy = true
    scheduleResync(session: activeSession)
    browser = factory.startBrowser(
      onState: { [weak self] state in
        self?.handleState(state, session: activeSession)
      },
      onChanges: { [weak self] changes in
        self?.handleChanges(changes, session: activeSession)
      }
    )
  }

  /// Emits a non-browse plugin event tagged with the current owner session
  /// (e.g. a registration denial or system stop).
  public func emitSystemEvent(_ event: BonjourEvent) {
    emit(BonjourBatch(session: ownerSession, events: [event]))
  }

  /// Flushes any pending coalesced changes for the active session right away.
  public func flushNow() {
    flush(session: session)
  }

  private func tearDownSession() {
    browser?.cancel()
    browser = nil
    flushTimer?.cancel()
    flushTimer = nil
    resyncTimer?.cancel()
    resyncTimer = nil
    liveResults.removeAll()
    emittedInstances.removeAll()
    pendingChanges.removeAll()
    emittedAlerts.removeAll()
  }

  private func handleState(_ state: BonjourBrowseState, session callbackSession: UInt64) {
    guard isRunning, callbackSession == session else { return }
    browserHealthy = state == .ready
    let event: BonjourEvent
    switch state {
    case .ready:
      return
    case .waitingDNS(let code, let message), .failedDNS(let code, let message):
      if code == BonjourBounds.policyDeniedCode {
        event = .permissionDenied(source: "browse", code: code, message: message)
      } else {
        event = .browseError(code: code, message: message)
      }
    case .error(let code, let message):
      event = .browseError(code: code, message: message)
    }
    let key = AlertKey(kind: event.kind, source: event.source, code: event.code)
    guard !emittedAlerts.contains(key), emittedAlerts.count < BonjourBounds.maxAlertsPerSession
    else {
      return
    }
    emittedAlerts.insert(key)
    emit(BonjourBatch(session: ownerSession, events: [event]))
  }

  private func handleChanges(_ changes: [BonjourChange], session callbackSession: UInt64) {
    guard isRunning, callbackSession == session else { return }
    var dirty = false
    for change in changes {
      switch change {
      case .added(let record), .changed(let record):
        guard let txt = validateBonjourRecord(record) else {
          // Missing, empty, or oversized TXT: ignore without touching any
          // existing live entry and without consuming a slot.
          continue
        }
        let instance = record.instance
        if let existing = liveResults[instance] {
          if existing == txt {
            continue
          }
          liveResults[instance] = txt
          pendingChanges[instance] = .found(txt)
          dirty = true
        } else {
          guard liveResults.count < BonjourBounds.maxLiveResults else {
            // Hard cap of 64 live results: drop newcomers until one leaves.
            continue
          }
          liveResults[instance] = txt
          pendingChanges[instance] = .found(txt)
          dirty = true
        }
      case .removed(let instance):
        if drop(instance) {
          dirty = true
        }
      }
    }
    if dirty && !pendingChanges.isEmpty {
      scheduleFlushIfNeeded(session: callbackSession)
    }
  }

  /// Forgets a tracked instance. True when Rust has to be told.
  private func drop(_ instance: String) -> Bool {
    guard liveResults.removeValue(forKey: instance) != nil else { return false }
    if emittedInstances.contains(instance) {
      pendingChanges[instance] = .lost
      return true
    }
    // Added and removed within the same burst before flush: cancel the
    // pending `found` so Rust never sees a phantom add/remove pair.
    pendingChanges.removeValue(forKey: instance)
    return false
  }

  private func scheduleResync(session activeSession: UInt64) {
    resyncTimer = scheduler.schedule(after: BonjourBounds.resyncInterval) { [weak self] in
      self?.resync(session: activeSession)
    }
  }

  /// Re-state what the browser still holds. Without this an unchanged peer is
  /// never mentioned again: Rust would expire it and its address hint, a batch
  /// Rust dropped would stay lost, and a newcomer refused at the 64 cap would
  /// never reach Rust, which alone knows whether it is paired.
  private func resync(session resyncSession: UInt64) {
    guard isRunning, resyncSession == session else { return }
    scheduleResync(session: resyncSession)
    guard browserHealthy, let browser = browser else { return }

    let present = Set(browser.currentInstances())
    // Tracked results the browser no longer holds: a removal we never saw.
    for instance in Array(liveResults.keys) where !present.contains(instance) {
      _ = drop(instance)
    }

    // Devices already tracked are re-stated every period, so a flood of
    // newcomers cannot push one out. The rest share the remaining room in turn.
    var window = liveResults.keys.sorted()
    let others = present.subtracting(window).sorted()
    let room = max(0, BonjourBounds.maxResyncRecords - window.count)
    if !others.isEmpty && room > 0 {
      let first = others.firstIndex { $0 > resyncAfter } ?? 0
      for offset in 0..<min(others.count, room) {
        resyncAfter = others[(first + offset) % others.count]
        window.append(resyncAfter)
      }
    }

    var current: [String: [String: String]] = [:]
    for record in browser.currentRecords(for: Set(window)) {
      if let txt = validateBonjourRecord(record) {
        current[record.instance] = txt
      }
    }
    for instance in window {
      // A tracked result whose TXT is unreadable right now keeps its last one.
      guard let txt = current[instance] ?? liveResults[instance] else { continue }
      if liveResults[instance] != nil || liveResults.count < BonjourBounds.maxLiveResults {
        liveResults[instance] = txt
      }
      pendingChanges[instance] = .found(txt)
    }
    flush(session: resyncSession)
  }

  private func scheduleFlushIfNeeded(session activeSession: UInt64) {
    guard flushTimer == nil else { return }
    flushTimer = scheduler.schedule(after: coalesceInterval) { [weak self] in
      self?.flush(session: activeSession)
    }
  }

  private func flush(session flushSession: UInt64) {
    guard isRunning, flushSession == session else { return }
    flushTimer?.cancel()
    flushTimer = nil
    guard !pendingChanges.isEmpty else { return }

    let snapshot = pendingChanges
    pendingChanges.removeAll()

    var events: [BonjourEvent] = []
    events.reserveCapacity(snapshot.count)
    for instance in snapshot.keys.sorted() {
      guard let change = snapshot[instance] else { continue }
      switch change {
      case .found(let txt):
        // Only tracked instances, so this set stays within the cap.
        if liveResults[instance] != nil {
          emittedInstances.insert(instance)
        }
        events.append(.found(instance: instance, txt: txt))
      case .lost:
        emittedInstances.remove(instance)
        events.append(.lost(instance: instance))
      }
    }
    emitInBatches(events)
  }

  /// Rust refuses a batch over its byte or event limit as a whole, so split by
  /// the encoded size. One validated record is far below the byte limit.
  private func emitInBatches(_ events: [BonjourEvent]) {
    let encoder = JSONEncoder()
    var batch: [BonjourEvent] = []
    var bytes = 0
    for event in events {
      let size = (try? encoder.encode(event).count) ?? BonjourBounds.maxBatchBytes
      if !batch.isEmpty
        && (batch.count >= BonjourBounds.maxBatchEvents
          || bytes + size + 1 > BonjourBounds.maxBatchBytes)
      {
        emit(BonjourBatch(session: ownerSession, events: batch))
        batch = []
        bytes = 0
      }
      batch.append(event)
      bytes += size + 1
    }
    if !batch.isEmpty {
      emit(BonjourBatch(session: ownerSession, events: batch))
    }
  }
}
