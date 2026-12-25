// Corvux iOS Bonjour plugin: publish and browse (I01 + I02).
//
// Advertises the iroh endpoint's UDP port as `_corvux-sync._tcp` through
// Apple's NetService API and browses peers with NWBrowser. Both need only the
// Local Network permission for a type declared in NSBonjourServices (TN3179),
// not the multicast entitlement.
//
// What it deliberately does NOT do:
//   - bind a socket. iroh already owns the UDP port, and an `NWListener`
//     would advertise ITS OWN port instead. NetService publishes any port.
//   - build or parse adverts, or make any trust decision. Rust supplies the
//     validated advert and owns pairing, identity checks, and LAN-IP filters.
//   - keep more than one registration or more than one browser.
//   - expose any webview-reachable command. Rust drives every entry point.
//
// Browse bounds, coalescing, session generation guards, and permission-denial
// filtering live in `BonjourCore.swift` so synthetic Swift unit tests verify
// them on macOS without a simulator or device.

import dnssd
import Foundation
import Network
import Tauri
import UIKit

/// `register` arguments. Keys are the JSON field names Rust sends
/// (`RegisterArgs` in `src/models.rs`); nothing is defaulted or derived.
struct RegisterArgs: Decodable {
  let instance: String
  let port: UInt16
  let txt: [String: String]
}

/// `register` result: what mDNSResponder actually registered, so Rust can
/// check that the advertised port is the one it asked for.
struct Registered: Encodable {
  let instance: String
  let port: UInt16
}

/// `startBrowse` arguments. Rust passes a backend-only `Channel` once (or
/// again when replacing the sink); Swift never touches `Plugin.listeners`.
struct StartBrowseArgs: Decodable {
  let handler: Channel?
}

/// `refresh` result: whether browsing restarted and whether an active live
/// registration was refreshed.
struct RefreshAck: Encodable {
  let browsing: Bool
  let refreshedAdvert: Bool
}

/// Forwards NetService callbacks to the plugin. `NetService.delegate` is weak,
/// so the plugin keeps this object alive.
final class PublisherDelegate: NSObject, NetServiceDelegate {
  weak var owner: IosBonjourPlugin?

  func netServiceDidPublish(_ sender: NetService) {
    owner?.published(sender)
  }

  func netService(_ sender: NetService, didNotPublish error: [String: NSNumber]) {
    owner?.failed(sender, error)
  }

  func netServiceDidStop(_ sender: NetService) {
    owner?.stopped(sender)
  }
}

private final class MainWorkCancellable: BonjourCancellable {
  private let item: DispatchWorkItem

  init(_ item: DispatchWorkItem) {
    self.item = item
  }

  func cancel() {
    item.cancel()
  }
}

private final class MainQueueScheduler: BonjourScheduler {
  func schedule(after delay: TimeInterval, _ work: @escaping () -> Void) -> BonjourCancellable {
    let item = DispatchWorkItem(block: work)
    DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
    return MainWorkCancellable(item)
  }
}

private final class NWBrowserHandle: BonjourBrowserHandle {
  private let browser: NWBrowser

  init(_ browser: NWBrowser) {
    self.browser = browser
  }

  func cancel() {
    browser.stateUpdateHandler = nil
    browser.browseResultsChangedHandler = nil
    browser.cancel()
  }

  func currentInstances() -> [String] {
    browser.browseResults.compactMap { SystemBrowserFactory.instanceName(from: $0) }
  }

  func currentRecords(for instances: Set<String>) -> [BonjourRawRecord] {
    browser.browseResults
      .filter { SystemBrowserFactory.instanceName(from: $0).map(instances.contains) ?? false }
      .map { SystemBrowserFactory.makeRecord(from: $0) }
  }
}

private final class SystemBrowserFactory: BonjourBrowserFactory {
  private let serviceType: String

  init(serviceType: String) {
    self.serviceType = serviceType
  }

  func startBrowser(
    onState: @escaping (BonjourBrowseState) -> Void,
    onChanges: @escaping ([BonjourChange]) -> Void
  ) -> BonjourBrowserHandle {
    let descriptor = NWBrowser.Descriptor.bonjourWithTXTRecord(type: serviceType, domain: nil)
    let browser = NWBrowser(for: descriptor, using: NWParameters())
    browser.stateUpdateHandler = { state in
      onState(Self.mapState(state))
    }
    browser.browseResultsChangedHandler = { _, changes in
      let mapped = changes.compactMap(Self.mapChange)
      if !mapped.isEmpty {
        onChanges(mapped)
      }
    }
    browser.start(queue: .main)
    return NWBrowserHandle(browser)
  }

  private static func mapState(_ state: NWBrowser.State) -> BonjourBrowseState {
    switch state {
    case .ready:
      return .ready
    case .waiting(let error):
      return mapError(error, waiting: true)
    case .failed(let error):
      return mapError(error, waiting: false)
    case .setup, .cancelled:
      return .ready
    @unknown default:
      return .ready
    }
  }

  private static func mapError(_ error: NWError, waiting: Bool) -> BonjourBrowseState {
    if case .dns(let dnsCode) = error {
      let code = Int32(dnsCode)
      let message = describeDNS(code)
      return waiting
        ? .waitingDNS(code: code, message: message)
        : .failedDNS(code: code, message: message)
    }
    return .error(code: -1, message: "Bonjour browse error: \(error)")
  }

  private static func mapChange(_ change: NWBrowser.Result.Change) -> BonjourChange? {
    switch change {
    case .identical:
      return nil
    case .added(let result):
      return .added(makeRecord(from: result))
    case .changed(old: _, new: let result, flags: _):
      return .changed(makeRecord(from: result))
    case .removed(let result):
      guard let instance = instanceName(from: result) else { return nil }
      return .removed(instance: instance)
    @unknown default:
      return nil
    }
  }

  fileprivate static func makeRecord(from result: NWBrowser.Result) -> BonjourRawRecord {
    guard let instance = instanceName(from: result) else {
      return BonjourRawRecord(instance: "", txt: nil, rawByteCount: nil)
    }
    guard case .bonjour(let txtRecord) = result.metadata else {
      return BonjourRawRecord(instance: instance, txt: nil, rawByteCount: nil)
    }
    let rawByteCount: Int?
    if #available(iOS 16.0, *) {
      rawByteCount = txtRecord.data.count
    } else {
      rawByteCount = nil
    }
    return BonjourRawRecord(
      instance: instance,
      txt: txtRecord.dictionary,
      rawByteCount: rawByteCount
    )
  }

  fileprivate static func instanceName(from result: NWBrowser.Result) -> String? {
    guard case .service(name: let name, type: _, domain: _, interface: _) = result.endpoint else {
      return nil
    }
    return name
  }
}

private func describeDNS(_ value: Int32) -> String {
  let reason: String
  switch value {
  case Int32(kDNSServiceErr_PolicyDenied):
    reason = "local network access denied (kDNSServiceErr_PolicyDenied)"
  case Int32(kDNSServiceErr_NameConflict):
    reason = "another device already uses this name (kDNSServiceErr_NameConflict)"
  case Int32(kDNSServiceErr_Unknown):
    reason = "mDNSResponder returned an unknown error (kDNSServiceErr_Unknown)"
  case Int32(kDNSServiceErr_NoMemory):
    reason = "out of memory (kDNSServiceErr_NoMemory)"
  default:
    reason = "DNSServiceErrorType \(value)"
  }
  return "\(reason), code \(value)"
}

class IosBonjourPlugin: Plugin {
  private static let domain = "local."
  // The service type `sync::discovery::mdns::SERVICE_TYPE` registers on every
  // other platform and NSBonjourServices declares. NetService wants the
  // trailing dot. `tests/ios_bundle_config.rs` ties the three together.
  private static let type = "_corvux-sync._tcp."
  // NWBrowser wants the service type without the trailing dot; deriving it
  // from `Self.type` keeps publish and browse permanently aligned.
  private static let browseType = type.hasSuffix(".") ? String(type.dropLast()) : type

  /// The ONE registration. Nil when nothing is up.
  private var service: NetService?
  /// Last accepted advert currently up (or pending). Cleared on deregister,
  /// failure, or system stop so foreground refresh never resurrects a stopped
  /// advert.
  private var activeAdvert: RegisterArgs?
  /// Bumped on every registration, so a callback for a service that was
  /// replaced or stopped in the meantime can be recognised and dropped.
  private var generation: UInt64 = 0
  /// The `register` call still waiting on mDNSResponder, if any.
  private var pending: (invoke: Invoke, generation: UInt64)?
  private let publisherDelegate = PublisherDelegate()

  /// Backend-only event channel supplied by Rust in `startBrowse`.
  /// Accessed on the main queue only (avoids racing `Plugin.listeners`).
  private var eventChannel: Channel?
  private lazy var browseController: BonjourBrowseController = {
    BonjourBrowseController(
      factory: SystemBrowserFactory(serviceType: Self.browseType),
      scheduler: MainQueueScheduler(),
      emit: { [weak self] batch in
        self?.sendBatch(batch)
      }
    )
  }()
  private var foregroundObserver: NSObjectProtocol?

  override init() {
    super.init()
    publisherDelegate.owner = self
    foregroundObserver = NotificationCenter.default.addObserver(
      forName: UIApplication.willEnterForegroundNotification,
      object: nil,
      queue: .main
    ) { [weak self] _ in
      self?.handleForeground()
    }
  }

  deinit {
    if let observer = foregroundObserver {
      NotificationCenter.default.removeObserver(observer)
    }
    browseController.stop()
    stopCurrent(reason: "plugin deinitialized", code: "gone")
  }

  /// Register `args`, replacing whatever was up. Resolves once mDNSResponder
  /// accepted the registration and rejects, with the DNSServiceErrorType as
  /// `code`, when it did not.
  @objc public func register(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(RegisterArgs.self)
    // NetService delivers its delegate callbacks on the run loop of the
    // thread that published, and this queue has none: publish on main.
    DispatchQueue.main.async { [weak self] in
      guard let self = self else {
        invoke.reject("Bonjour plugin is gone", code: "gone")
        return
      }
      self.replace(with: args, invoke: invoke)
    }
  }

  /// Stop the current registration. Nothing up is a success, so Rust's
  /// withdraw stays idempotent even after a timeout on either side.
  @objc public func deregister(_ invoke: Invoke) throws {
    DispatchQueue.main.async { [weak self] in
      guard let self = self else {
        invoke.reject("Bonjour plugin is gone", code: "gone")
        return
      }
      self.activeAdvert = nil
      self.stopCurrent(
        reason: "registration withdrawn before it completed", code: "withdrawn")
      invoke.resolve()
    }
  }

  /// Start (or replace) the single native Bonjour browse session.
  /// Events are pushed over the optional backend-only `Channel`.
  @objc public func startBrowse(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(StartBrowseArgs.self)
    DispatchQueue.main.async { [weak self] in
      guard let self = self else {
        invoke.reject("Bonjour plugin is gone", code: "gone")
        return
      }
      if let handler = args.handler {
        self.eventChannel = handler
      }
      let session = self.browseController.start()
      invoke.resolve(["session": session])
    }
  }

  /// Stop browsing immediately, drop pending events, and release the channel.
  @objc public func stopBrowse(_ invoke: Invoke) throws {
    DispatchQueue.main.async { [weak self] in
      guard let self = self else {
        invoke.reject("Bonjour plugin is gone", code: "gone")
        return
      }
      self.browseController.stop()
      self.eventChannel = nil
      invoke.resolve()
    }
  }

  /// Explicitly refresh browsing (if running) and the live advert (if active
  /// and not already pending), without creating duplicates.
  @objc public func refresh(_ invoke: Invoke) throws {
    DispatchQueue.main.async { [weak self] in
      guard let self = self else {
        invoke.reject("Bonjour plugin is gone", code: "gone")
        return
      }
      let ack = self.performForegroundRefresh()
      invoke.resolve(ack)
    }
  }

  // MARK: - main queue only below this line

  private func handleForeground() {
    _ = performForegroundRefresh()
  }

  private func performForegroundRefresh() -> RefreshAck {
    let browsing = browseController.refresh()
    var refreshedAdvert = false
    if let advert = activeAdvert,
      shouldRefreshAdvertOnForeground(
        hasActiveAdvert: true,
        hasLiveService: service != nil,
        hasPendingRegister: pending != nil
      )
    {
      replace(with: advert, invoke: nil)
      refreshedAdvert = true
    }
    return RefreshAck(browsing: browsing, refreshedAdvert: refreshedAdvert)
  }

  private func sendBatch(_ batch: BonjourBatch) {
    guard let channel = eventChannel else { return }
    do {
      try channel.send(batch)
    } catch {
      // Encoding failed for this batch; do not crash the plugin.
    }
  }

  private func replace(with args: RegisterArgs, invoke: Invoke?) {
    let service = NetService(
      domain: Self.domain,
      type: Self.type,
      name: args.instance,
      port: Int32(args.port))
    service.delegate = publisherDelegate
    // The record goes on BEFORE the live registration is touched, so one that
    // cannot be set cannot take a good advert down.
    guard service.setTXTRecord(txtData(args.txt)) else {
      invoke?.reject("could not set the TXT record Rust sent", code: "txt-encode")
      return
    }
    // One registration at a time: the previous one goes down first.
    stopCurrent(reason: "registration replaced before it completed", code: "superseded")
    generation &+= 1
    self.service = service
    activeAdvert = args
    if let invoke = invoke {
      pending = (invoke, generation)
    }
    service.schedule(in: .main, forMode: .common)
    service.publish()
  }

  /// The record exactly as Rust sent it: `key=value` strings in the DNS-SD
  /// TXT wire format. Nothing is added, defaulted or derived here.
  private func txtData(_ txt: [String: String]) -> Data {
    NetService.data(fromTXTRecord: txt.mapValues { Data($0.utf8) })
  }

  /// Take the current service down and forget it. A `register` that is still
  /// waiting is answered first, so Rust never sits out its bound for nothing.
  private func stopCurrent(reason: String, code: String) {
    let waiting = pending
    pending = nil
    waiting?.invoke.reject(reason, code: code)
    if let service = service {
      service.delegate = nil
      service.stop()
    }
    service = nil
  }

  /// False for a callback about a registration that was replaced or stopped.
  private func isCurrent(_ sender: NetService, _ generation: UInt64) -> Bool {
    sender === service && generation == self.generation
  }

  func published(_ sender: NetService) {
    guard let waiting = pending, isCurrent(sender, waiting.generation) else { return }
    pending = nil
    // What was registered, not what was asked for.
    waiting.invoke.resolve(
      Registered(instance: sender.name, port: UInt16(clamping: sender.port)))
  }

  func failed(_ sender: NetService, _ error: [String: NSNumber]) {
    guard sender === service else { return }
    let waiting = pending
    let matchesPending = waiting.map { isCurrent(sender, $0.generation) } ?? false
    if matchesPending {
      pending = nil
    }
    // Nothing is up for this service; do not keep a dead one in the slot or
    // silently resurrect it on foreground without Rust.
    sender.delegate = nil
    service = nil
    activeAdvert = nil
    let codeNumber = error[NetService.errorCode] ?? NSNumber(value: -1)
    let code = codeNumber.int32Value
    let message = "Bonjour registration failed: \(describeDNS(code))"
    for event in registrationFailureEvents(
      instance: sender.name, code: code, message: message, callerWaiting: matchesPending)
    {
      browseController.emitSystemEvent(event)
    }
    if matchesPending {
      waiting?.invoke.reject(message, code: codeNumber.stringValue)
    }
  }

  func stopped(_ sender: NetService) {
    // A service we stopped ourselves was dropped from the slot before its
    // callback could arrive, so this is the SYSTEM stopping the live one
    // (for example while the app was suspended). Nothing is up any more;
    // Rust's next publish brings it back.
    guard sender === service else { return }
    let stoppedInstance = sender.name
    activeAdvert = nil
    stopCurrent(reason: "registration stopped before it completed", code: "stopped")
    browseController.emitSystemEvent(.registrationStopped(instance: stoppedInstance))
  }
}

@_cdecl("init_plugin_ios_bonjour")
public func initPlugin() -> Plugin {
  return IosBonjourPlugin()
}
