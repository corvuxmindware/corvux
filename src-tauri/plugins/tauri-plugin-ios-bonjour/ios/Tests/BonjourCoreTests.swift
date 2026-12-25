// Synthetic unit tests for BonjourCore.swift (I02).
// Compiles and runs directly on macOS via `swiftc` with no simulator, device,
// or Tauri/UIKit dependency:
//   swiftc ios/Sources/BonjourCore.swift ios/Tests/BonjourCoreTests.swift \
//     -o /tmp/bonjour-core-tests && /tmp/bonjour-core-tests

import Foundation

// MARK: - Minimal deterministic test harness

private var failures: [String] = []
private var passedCount = 0

private func expect(_ condition: @autoclosure () -> Bool, _ message: String, line: Int = #line) {
  if !condition() {
    failures.append("line \(line): \(message)")
  }
}

private func expectEqual<T: Equatable>(
  _ actual: T,
  _ expected: T,
  _ message: String = "",
  line: Int = #line
) {
  if actual != expected {
    failures.append("line \(line): \(message) — got \(actual), expected \(expected)")
  }
}

private func test(_ name: String, _ body: () -> Void) {
  let before = failures.count
  body()
  if failures.count == before {
    passedCount += 1
    print("PASS \(name)")
  } else {
    print("FAIL \(name)")
  }
}

// MARK: - Fakes

private final class FakeCancellable: BonjourCancellable {
  var cancelled = false
  func cancel() { cancelled = true }
}

private final class FakeScheduler: BonjourScheduler {
  struct Entry {
    let delay: TimeInterval
    let token: FakeCancellable
    let work: () -> Void
  }

  /// Coalescing flush timers (well under a second).
  private(set) var entries: [Entry] = []
  /// Periodic timers (seconds). Kept apart so a test fires exactly one kind.
  private(set) var periodic: [Entry] = []

  func schedule(after delay: TimeInterval, _ work: @escaping () -> Void) -> BonjourCancellable {
    let token = FakeCancellable()
    if delay < 1 {
      entries.append(Entry(delay: delay, token: token, work: work))
    } else {
      periodic.append(Entry(delay: delay, token: token, work: work))
    }
    return token
  }

  /// One period elapses: every periodic timer armed so far fires once.
  func firePeriod(ignoringCancel: Bool = false) {
    let snapshot = periodic
    periodic.removeAll()
    for entry in snapshot where ignoringCancel || !entry.token.cancelled {
      entry.work()
    }
  }

  /// Fires the entry even if cancelled, to prove stale timers are ignored by
  /// the controller's session guard as well as cancelled on teardown.
  func fireLast(ignoringCancel: Bool = false) {
    guard let entry = entries.popLast() else { return }
    if ignoringCancel || !entry.token.cancelled {
      entry.work()
    }
  }

  func fireAll(ignoringCancel: Bool = false) {
    let snapshot = entries
    entries.removeAll()
    for entry in snapshot {
      if ignoringCancel || !entry.token.cancelled {
        entry.work()
      }
    }
  }
}

private final class FakeBrowserHandle: BonjourBrowserHandle {
  var cancelled = false
  /// What the browser currently sees (`NWBrowser.browseResults`).
  var records: [BonjourRawRecord] = []
  /// How many records each re-statement asked to have converted.
  private(set) var converted: [Int] = []
  func currentInstances() -> [String] { records.map(\.instance) }
  func currentRecords(for instances: Set<String>) -> [BonjourRawRecord] {
    let asked = records.filter { instances.contains($0.instance) }
    converted.append(asked.count)
    return asked
  }
  let onCancel: (() -> Void)?

  init(onCancel: (() -> Void)? = nil) {
    self.onCancel = onCancel
  }

  func cancel() {
    cancelled = true
    onCancel?()
  }
}

private final class FakeBrowserFactory: BonjourBrowserFactory {
  struct Started {
    let handle: FakeBrowserHandle
    let onState: (BonjourBrowseState) -> Void
    let onChanges: ([BonjourChange]) -> Void
  }

  var onCancelHook: (() -> Void)?
  private(set) var started: [Started] = []

  func startBrowser(
    onState: @escaping (BonjourBrowseState) -> Void,
    onChanges: @escaping ([BonjourChange]) -> Void
  ) -> BonjourBrowserHandle {
    let handle = FakeBrowserHandle(onCancel: onCancelHook)
    started.append(Started(handle: handle, onState: onState, onChanges: onChanges))
    return handle
  }

  var activeCount: Int {
    started.filter { !$0.handle.cancelled }.count
  }
}

private func makeFixture() -> (
  controller: BonjourBrowseController,
  factory: FakeBrowserFactory,
  scheduler: FakeScheduler,
  emitted: () -> [BonjourBatch]
) {
  let factory = FakeBrowserFactory()
  let scheduler = FakeScheduler()
  var batches: [BonjourBatch] = []
  let controller = BonjourBrowseController(
    factory: factory,
    scheduler: scheduler,
    coalesceInterval: 0.25,
    emit: { batches.append($0) }
  )
  return (controller, factory, scheduler, { batches })
}

/// Batches that carry discovery results or alerts, without the restart notice
/// a foreground refresh sends first.
private func dataBatches(_ batches: [BonjourBatch]) -> [BonjourBatch] {
  batches.filter { !$0.events.contains { $0.kind == "browseRestarted" } }
}

private func foundInstances(_ batches: [BonjourBatch]) -> [String] {
  batches.flatMap { $0.events }.filter { $0.kind == "found" }.compactMap { $0.instance }
}

private func instanceName(_ i: Int) -> String {
  String(format: "corvux-%016x", i)
}

private func sampleTxt(port: String = "52012", suffix: String = "") -> [String: String] {
  [
    "device_id": String(repeating: "ab", count: 16),
    "port": port,
    "iroh_addrs": "192.168.1.5:\(port)\(suffix)",
  ]
}

// MARK: - Tests

@main
struct BonjourCoreTests {
  static func main() {
    runAllTests()
  }
}

private func runAllTests() {
test("additions and changes emit newest TXT and dedupe identical updates") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  let session = controller.start()
  let b = factory.started[0]

  b.onChanges([
    .added(BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt(port: "4000"))),
    .changed(BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt(port: "5000"))),
    .changed(BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt(port: "5000"))),
  ])

  expectEqual(scheduler.entries.count, 1, "one coalesced timer scheduled")
  expectEqual(scheduler.entries[0].delay, 0.25, "250 ms coalesce window")
  expectEqual(emitted().count, 0, "not emitted before flush")

  scheduler.fireAll()
  expectEqual(emitted().count, 1, "one batch emitted")
  expectEqual(emitted()[0].session, session)
  expectEqual(
    emitted()[0].events,
    [.found(instance: "corvux-0001020304050607", txt: sampleTxt(port: "5000"))]
  )

  // Identical repeat update emits nothing.
  b.onChanges([
    .changed(BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt(port: "5000")))
  ])
  expectEqual(scheduler.entries.count, 0, "identical TXT schedules no flush")
}

test("missing and empty TXT are ignored and do not evict live peers") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]

  b.onChanges([
    .added(BonjourRawRecord(instance: "corvux-missing", txt: nil)),
    .added(BonjourRawRecord(instance: "corvux-empty", txt: [:])),
    .added(BonjourRawRecord(instance: "corvux-good", txt: sampleTxt(port: "4000"))),
  ])
  scheduler.fireAll()
  expectEqual(controller.liveResults.count, 1)
  expectEqual(
    emitted()[0].events,
    [.found(instance: "corvux-good", txt: sampleTxt(port: "4000"))]
  )

  // Malformed update on an existing live entry must leave it untouched.
  b.onChanges([
    .changed(BonjourRawRecord(instance: "corvux-good", txt: nil)),
    .changed(BonjourRawRecord(instance: "corvux-good", txt: [:])),
  ])
  expectEqual(scheduler.entries.count, 0, "malformed update schedules no flush")
  expectEqual(controller.liveResults["corvux-good"], sampleTxt(port: "4000"))
}

test("oversized TXT, oversized entry, too many keys, and bad instance names are dropped") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]

  // Exactly 1024 total bytes across 5 valid entries (`a=` + 202 = 204 * 4 = 816,
  // `e=` + 206 = 208 -> 1024) must be accepted.
  let exact1024: [String: String] = [
    "a": String(repeating: "x", count: 202),
    "b": String(repeating: "x", count: 202),
    "c": String(repeating: "x", count: 202),
    "d": String(repeating: "x", count: 202),
    "e": String(repeating: "x", count: 206),
  ]
  let over1024: [String: String] = [
    "a": String(repeating: "x", count: 202),
    "b": String(repeating: "x", count: 202),
    "c": String(repeating: "x", count: 202),
    "d": String(repeating: "x", count: 202),
    "e": String(repeating: "x", count: 207),
  ]
  var tooManyKeys: [String: String] = [:]
  for i in 0..<17 {
    tooManyKeys["k\(i)"] = "v"
  }
  let overEntry = ["a": String(repeating: "x", count: 254)] // 256 bytes

  b.onChanges([
    .added(BonjourRawRecord(instance: "", txt: sampleTxt())),
    .added(BonjourRawRecord(instance: String(repeating: "z", count: 256), txt: sampleTxt())),
    .added(BonjourRawRecord(instance: "corvux-rawbig", txt: sampleTxt(), rawByteCount: 1025)),
    .added(BonjourRawRecord(instance: "corvux-over1024", txt: over1024)),
    .added(BonjourRawRecord(instance: "corvux-overentry", txt: overEntry)),
    .added(BonjourRawRecord(instance: "corvux-manykeys", txt: tooManyKeys)),
    .added(BonjourRawRecord(instance: "corvux-exact1024", txt: exact1024)),
  ])
  scheduler.fireAll()

  expectEqual(Array(controller.liveResults.keys), ["corvux-exact1024"])
  expectEqual(emitted().count, 1)
  expectEqual(emitted()[0].events.count, 1)
  expectEqual(emitted()[0].events[0].instance, "corvux-exact1024")
}

test("removal emits lost only for previously emitted live entries") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]

  // Added and removed before flush -> no phantom add/lost pair.
  b.onChanges([
    .added(BonjourRawRecord(instance: "corvux-ephemeral", txt: sampleTxt())),
    .removed(instance: "corvux-ephemeral"),
    .removed(instance: "corvux-unknown"),
  ])
  scheduler.fireAll()
  expectEqual(emitted().count, 0, "ephemeral add+remove emits nothing")
  expectEqual(controller.liveResults.count, 0)

  // Added, flushed, then removed -> emits lost.
  b.onChanges([.added(BonjourRawRecord(instance: "corvux-live", txt: sampleTxt()))])
  scheduler.fireAll()
  expectEqual(emitted().count, 1)
  expectEqual(emitted()[0].events[0].kind, "found")

  b.onChanges([.removed(instance: "corvux-live")])
  scheduler.fireAll()
  expectEqual(emitted().count, 2)
  expectEqual(emitted()[1].events, [.lost(instance: "corvux-live")])
  expectEqual(controller.liveResults.count, 0)
}

test("burst limits cap live results at 64 and reopen slots on removal") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]

  let burst = (0..<80).map { i in
    BonjourChange.added(
      BonjourRawRecord(instance: String(format: "corvux-%016x", i), txt: sampleTxt())
    )
  }
  b.onChanges(burst)
  scheduler.fireAll()

  expectEqual(controller.liveResults.count, 64, "live results capped at 64")
  expectEqual(emitted().count, 1)
  expectEqual(emitted()[0].events.count, 64, "first flush capped at 64")

  // Removing one frees a single slot.
  b.onChanges([
    .removed(instance: String(format: "corvux-%016x", 0)),
    .added(BonjourRawRecord(instance: "corvux-replacement000000", txt: sampleTxt())),
    .added(BonjourRawRecord(instance: "corvux-overflow000000000", txt: sampleTxt())),
  ])
  scheduler.fireAll()
  expectEqual(controller.liveResults.count, 64)
  expect(controller.liveResults["corvux-replacement000000"] != nil, "replacement admitted")
  expect(controller.liveResults["corvux-overflow000000000"] == nil, "overflow dropped")
}

test("foreground refresh replaces running browser without duplicates and skips when stopped") {
  let (controller, factory, scheduler, emitted) = makeFixture()

  // Refresh while stopped must do nothing.
  expectEqual(controller.refresh(), false)
  expectEqual(factory.started.count, 0)

  let owner1 = controller.start()
  let s1 = controller.currentSession
  expectEqual(owner1, controller.ownerSession)
  expectEqual(factory.activeCount, 1)
  factory.started[0].onChanges([
    .added(BonjourRawRecord(instance: "corvux-a", txt: sampleTxt()))
  ])
  scheduler.fireAll()
  expectEqual(emitted().count, 1)
  expectEqual(emitted()[0].session, owner1)

  // Rapid foreground refreshes must keep `ownerSession` stable for Rust while
  // bumping the internal `currentSession` to drop stale browser callbacks.
  expectEqual(controller.refresh(), true)
  expectEqual(controller.refresh(), true)
  let s2 = controller.currentSession
  expect(s2 > s1, "internal session bumped on foreground refresh")
  expectEqual(controller.ownerSession, owner1, "owner session preserved across refresh")
  expectEqual(factory.started.count, 3)
  expect(factory.started[0].handle.cancelled, "first browser cancelled")
  expect(factory.started[1].handle.cancelled, "second browser cancelled")
  expectEqual(factory.activeCount, 1, "only one active browser")
  expectEqual(controller.liveResults.count, 0, "stale results cleared")

  // Stale callback from the pre-refresh browser is still dropped.
  factory.started[0].onChanges([
    .added(BonjourRawRecord(instance: "corvux-stale", txt: sampleTxt()))
  ])
  scheduler.fireAll()
  expectEqual(dataBatches(emitted()).count, 1, "pre-refresh browser callback dropped")

  // Returning peer with identical TXT is reported again under `owner1` so
  // Rust does not drop post-foreground events.
  factory.started[2].onChanges([
    .added(BonjourRawRecord(instance: "corvux-a", txt: sampleTxt()))
  ])
  scheduler.fireAll()
  expectEqual(dataBatches(emitted()).count, 2)
  expectEqual(dataBatches(emitted())[1].session, owner1)
  expectEqual(dataBatches(emitted())[1].events, [.found(instance: "corvux-a", txt: sampleTxt())])

  // Stopping and restarting (roost switch) must advance `ownerSession`.
  controller.stop()
  let owner2 = controller.start()
  expect(owner2 > owner1, "owner session bumped after stop + start")

  // Active-advert refresh policy helper checks.
  expectEqual(
    shouldRefreshAdvertOnForeground(
      hasActiveAdvert: true, hasLiveService: true, hasPendingRegister: false),
    true
  )
  expectEqual(
    shouldRefreshAdvertOnForeground(
      hasActiveAdvert: false, hasLiveService: true, hasPendingRegister: false),
    false
  )
  expectEqual(
    shouldRefreshAdvertOnForeground(
      hasActiveAdvert: true, hasLiveService: false, hasPendingRegister: false),
    false
  )
  expectEqual(
    shouldRefreshAdvertOnForeground(
      hasActiveAdvert: true, hasLiveService: true, hasPendingRegister: true),
    false
  )
}

test("stop cancels browser and timer and drops all stale callbacks including sync cancel") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  // Even if cancelling the old browser fires a callback synchronously during
  // start()/refresh(), the bumped session guard must drop it.
  factory.onCancelHook = {
    if let first = factory.started.first {
      first.onState(.failedDNS(code: -65570, message: "sync cancel"))
      first.onChanges([.added(BonjourRawRecord(instance: "corvux-sync", txt: sampleTxt()))])
    }
  }

  controller.start()
  let b1 = factory.started[0]
  b1.onChanges([.added(BonjourRawRecord(instance: "corvux-pending", txt: sampleTxt()))])
  expectEqual(scheduler.entries.count, 1)

  controller.stop()
  expect(b1.handle.cancelled, "browser cancelled on stop")
  expectEqual(controller.isRunning, false)
  expectEqual(controller.liveResults.count, 0)

  // Stale timer firing even ignoring cancel, plus stale results and state error.
  scheduler.fireAll(ignoringCancel: true)
  b1.onChanges([.added(BonjourRawRecord(instance: "corvux-late", txt: sampleTxt()))])
  b1.onState(.waitingDNS(code: -65570, message: "late denied"))
  expectEqual(emitted().count, 0, "all callbacks from stopped session dropped")

  // Restart and refresh: sync cancel hook triggers on b2 cancel and is dropped.
  let owner2 = controller.start()
  let s2 = controller.currentSession
  expectEqual(controller.refresh(), true, "refresh restarts running browser")
  expect(controller.currentSession > s2, "internal session advanced")
  expectEqual(controller.ownerSession, owner2, "owner session unchanged on refresh")
  expectEqual(dataBatches(emitted()).count, 0, "sync cancel callbacks dropped")
  expectEqual(factory.activeCount, 1)
}

test("refresh keeps the owner session on alerts and system events and drops pre-refresh timers") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  let owner = controller.start()

  // A change queued before a foreground refresh: its flush timer must never
  // emit, even if it fires after being cancelled.
  factory.started[0].onChanges([
    .added(BonjourRawRecord(instance: "corvux-pending", txt: sampleTxt()))
  ])
  expectEqual(scheduler.entries.count, 1, "flush timer scheduled before refresh")
  expectEqual(controller.refresh(), true)
  scheduler.fireAll(ignoringCancel: true)
  expectEqual(dataBatches(emitted()).count, 0, "pre-refresh flush timer dropped")

  // A denial reported by the refreshed browser carries the owner session that
  // Rust accepts (it carried the internal session before the I05 fix).
  factory.started[1].onState(
    .waitingDNS(code: BonjourBounds.policyDeniedCode, message: "denied"))
  expectEqual(dataBatches(emitted()).count, 1)
  expectEqual(dataBatches(emitted())[0].session, owner, "alert after refresh carries the owner session")
  expectEqual(dataBatches(emitted())[0].events[0].kind, "permissionDenied")

  // The pre-refresh browser's alert is still dropped.
  factory.started[0].onState(
    .waitingDNS(code: BonjourBounds.policyDeniedCode, message: "stale"))
  expectEqual(dataBatches(emitted()).count, 1, "pre-refresh browser alert dropped")

  // System events after a refresh carry the owner session too.
  controller.emitSystemEvent(.registrationStopped(instance: "corvux-0123456789abcdef"))
  expectEqual(dataBatches(emitted()).count, 2)
  expectEqual(dataBatches(emitted())[1].session, owner, "system event after refresh carries the owner session")

  // After stop, a system event carries a retired owner that Rust rejects.
  controller.stop()
  controller.emitSystemEvent(.registrationStopped(instance: "corvux-0123456789abcdef"))
  expectEqual(dataBatches(emitted()).count, 3)
  expect(dataBatches(emitted())[2].session != owner, "system event after stop uses a retired owner session")
}

test("permission denial is emitted only on kDNSServiceErr_PolicyDenied and deduped") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]

  // Empty browse results and ready state must never report denial.
  b.onState(.ready)
  b.onChanges([])
  scheduler.fireAll()
  expectEqual(emitted().count, 0)

  // Other DNS and non-DNS errors emit browseError, not permissionDenied.
  b.onState(.waitingDNS(code: -65537, message: "unknown"))
  b.onState(.error(code: -1, message: "other"))
  expectEqual(emitted().count, 2)
  expectEqual(emitted()[0].events[0].kind, "browseError")
  expectEqual(emitted()[1].events[0].kind, "browseError")

  // Confirmed PolicyDenied (-65570) emits permissionDenied once per session.
  b.onState(.waitingDNS(code: BonjourBounds.policyDeniedCode, message: "denied"))
  b.onState(.failedDNS(code: BonjourBounds.policyDeniedCode, message: "denied again"))
  expectEqual(emitted().count, 3, "duplicate denial suppressed within session")
  expectEqual(emitted()[2].events[0].kind, "permissionDenied")
  expectEqual(emitted()[2].events[0].source, "browse")
  expectEqual(emitted()[2].events[0].code, -65570)
}

test("BonjourBatch encodes exact JSON wire keys expected by Rust") {
  let batch = BonjourBatch(
    session: 7,
    events: [
      .found(instance: "corvux-0123456789abcdef", txt: ["port": "52012"]),
      .lost(instance: "corvux-0123456789abcdef"),
      .permissionDenied(source: "browse", code: -65570, message: "denied"),
      .browseError(code: -65537, message: "unknown"),
      .registrationStopped(instance: "corvux-0123456789abcdef"),
    ]
  )
  let data = try! JSONEncoder().encode(batch)
  let obj = try! JSONSerialization.jsonObject(with: data) as! [String: Any]
  expectEqual(obj["session"] as? Int, 7)
  let events = obj["events"] as! [[String: Any]]
  expectEqual(events.count, 5)
  expectEqual(events[0]["kind"] as? String, "found")
  expectEqual(events[0]["instance"] as? String, "corvux-0123456789abcdef")
  expectEqual((events[0]["txt"] as? [String: String])?["port"], "52012")
  expectEqual(events[1]["kind"] as? String, "lost")
  expectEqual(events[2]["kind"] as? String, "permissionDenied")
  expectEqual(events[2]["source"] as? String, "browse")
  expectEqual(events[2]["code"] as? Int, -65570)
  expectEqual(events[3]["kind"] as? String, "browseError")
  expectEqual(events[4]["kind"] as? String, "registrationStopped")
}

test("a flush larger than one Rust batch is split so nothing is dropped") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  // Valid TXT records (<= 1 KiB, <= 255 bytes per entry) whose JSON form is
  // six times longer: 64 of them are far over Rust's 96 KiB batch limit.
  let wide = String(repeating: "\u{01}", count: 200)
  let txt = ["a": wide, "b": wide, "c": wide, "d": wide]
  factory.started[0].onChanges(
    (0..<64).map { .added(BonjourRawRecord(instance: instanceName($0), txt: txt)) })
  scheduler.fireAll()

  expect(emitted().count > 1, "split into several batches, got \(emitted().count)")
  for batch in emitted() {
    let bytes = try! JSONEncoder().encode(batch).count
    expect(bytes <= 96 * 1024, "batch of \(bytes) bytes exceeds Rust's 96 KiB limit")
    expect(batch.events.count <= 128, "batch of \(batch.events.count) events")
    expectEqual(batch.session, controller.ownerSession)
  }
  expectEqual(Set(foundInstances(emitted())).count, 64, "every record delivered")
}

test("a device that arrives while all 64 slots are full is still delivered") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]
  let crowd = (0..<64).map {
    BonjourRawRecord(instance: instanceName($0), txt: sampleTxt())
  }
  let late = BonjourRawRecord(instance: "corvux-ffffffffffffffff", txt: sampleTxt(port: "4000"))
  b.handle.records = crowd
  b.onChanges(crowd.map { .added($0) })
  scheduler.fireAll()

  // NWBrowser reports an addition once. It keeps the result in its set.
  b.handle.records = crowd + [late]
  b.onChanges([.added(late)])
  scheduler.fireAll()
  scheduler.firePeriod()
  scheduler.fireAll()

  expect(
    foundInstances(emitted()).contains(late.instance),
    "the newcomer must reach Rust, which decides whether it is paired")
  expect(controller.liveResults.count <= 64, "tracked results stay capped")
}

test("an unchanged peer is re-stated while the browser sees it and lost once it is gone") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let b = factory.started[0]
  let peer = BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt())
  b.handle.records = [peer]
  b.onChanges([.added(peer)])
  scheduler.fireAll()
  expectEqual(foundInstances(emitted()).count, 1)

  // Twelve periods: longer than Rust's five-minute expiry.
  for _ in 0..<12 {
    scheduler.firePeriod()
    scheduler.fireAll()
  }
  expectEqual(foundInstances(emitted()).count, 13, "re-stated once per period")

  // The browser no longer holds it (its removal callback was never seen).
  b.handle.records = []
  scheduler.firePeriod()
  scheduler.fireAll()
  scheduler.firePeriod()
  scheduler.fireAll()
  let lost = emitted().flatMap { $0.events }.filter { $0.kind == "lost" }
  expectEqual(lost.count, 1, "reported lost exactly once")
  expectEqual(foundInstances(emitted()).count, 13, "and no longer re-stated")
  expectEqual(controller.liveResults.count, 0)
}

test("re-statement stops with the session and while the browser is unhealthy") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let peer = BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt())
  factory.started[0].handle.records = [peer]

  factory.started[0].onState(.failedDNS(code: -65537, message: "dead"))
  let afterError = emitted().count
  scheduler.firePeriod()
  scheduler.fireAll()
  expectEqual(emitted().count, afterError, "a failed browser's results are not re-stated")
  factory.started[0].onState(.ready)
  scheduler.firePeriod()
  scheduler.fireAll()
  expectEqual(foundInstances(emitted()).count, 1, "healthy again")

  // A timer from before a foreground refresh or a stop never emits.
  expectEqual(controller.refresh(), true)
  let afterRefresh = emitted().count
  scheduler.firePeriod(ignoringCancel: false)
  scheduler.fireAll()
  expectEqual(emitted().count, afterRefresh, "the new browser has no results yet")
  factory.started[1].handle.records = [peer]
  controller.stop()
  scheduler.firePeriod(ignoringCancel: true)
  scheduler.fireAll(ignoringCancel: true)
  expectEqual(emitted().count, afterRefresh, "nothing after stop")
}

test("a foreground refresh announces the restart before any new result") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  let owner = controller.start()
  expectEqual(emitted().count, 0, "a first start announces nothing")
  let peer = BonjourRawRecord(instance: "corvux-0001020304050607", txt: sampleTxt())
  factory.started[0].onChanges([.added(peer)])
  scheduler.fireAll()

  expectEqual(controller.refresh(), true)
  factory.started[1].onChanges([.added(peer)])
  scheduler.fireAll()

  expectEqual(
    emitted().map { $0.events[0].kind }, ["found", "browseRestarted", "found"],
    "restart notice sits between the old and the new sighting")
  expect(emitted().allSatisfy { $0.session == owner }, "all under the owner session")
}

test("more results than one snapshot carries are all re-stated in turn") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let many = (0..<600).map {
    BonjourRawRecord(instance: instanceName($0), txt: sampleTxt())
  }
  factory.started[0].handle.records = many
  var perPeriod: [Int] = []
  for _ in 0..<3 {
    let before = foundInstances(emitted()).count
    scheduler.firePeriod()
    scheduler.fireAll()
    perPeriod.append(foundInstances(emitted()).count - before)
  }
  expect(perPeriod.allSatisfy { $0 > 0 && $0 <= 256 }, "bounded work per period: \(perPeriod)")
  expectEqual(Set(foundInstances(emitted())).count, 600, "every record had its turn")
  expect(controller.liveResults.count <= 64, "tracked results stay capped")
}

test("devices already tracked are re-stated every period however crowded the network gets") {
  let (controller, factory, scheduler, emitted) = makeFixture()
  controller.start()
  let known = BonjourRawRecord(instance: "zz-known", txt: sampleTxt())  // sorts last
  factory.started[0].onChanges([.added(known)])
  scheduler.fireAll()
  let crowd = (0..<2000).map { BonjourRawRecord(instance: instanceName($0), txt: sampleTxt()) }
  factory.started[0].handle.records = crowd + [known]
  for period in 0..<5 {
    let before = foundInstances(emitted()).filter { $0 == "zz-known" }.count
    scheduler.firePeriod()
    scheduler.fireAll()
    let after = foundInstances(emitted()).filter { $0 == "zz-known" }.count
    expect(after == before + 1, "period \(period): the tracked device was not re-stated")
  }
  let converted = factory.started[0].handle.converted
  expect(converted.count == 5 && converted.allSatisfy { $0 <= 256 }, "converted: \(converted)")
}

test("a failed re-publish with no caller waiting tells Rust the advert stopped") {
  let denied = BonjourBounds.policyDeniedCode
  func kinds(_ code: Int32, callerWaiting: Bool) -> [String] {
    registrationFailureEvents(
      instance: "me", code: code, message: "m", callerWaiting: callerWaiting
    ).map(\.kind)
  }
  expectEqual(kinds(-65548, callerWaiting: false), ["registrationStopped"])
  expectEqual(kinds(-65548, callerWaiting: true), [])
  expectEqual(kinds(denied, callerWaiting: false), ["permissionDenied", "registrationStopped"])
  expectEqual(kinds(denied, callerWaiting: true), ["permissionDenied"])
}

// MARK: - Summary

if !failures.isEmpty {
  print("\nFAILURES (\(failures.count)):")
  for failure in failures {
    print("  - \(failure)")
  }
  exit(1)
}
print("\nALL \(passedCount) SWIFT TESTS PASSED.")
}
