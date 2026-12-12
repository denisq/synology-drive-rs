// sdrive's File Provider extension: on-demand files for a NAS folder.
//
// Deliberately thin. Every question goes to the sdrive agent on 127.0.0.1 (port and token come
// from the domain's userInfo; see src/fileprovider.rs for the protocol). The agent talks to the
// NAS, so this sandboxed process never needs the Local Network permission that blocks the
// official client's extension. Browse, open (download on demand), free up space, and, where the
// agent allows writes, create, edit, rename, move and delete (to the Drive recycle bin).
import Darwin
import FileProvider
import UniformTypeIdentifiers

struct AgentError: Error {
    let message: String
    let missing: Bool
}

final class Agent {
    let port: UInt16
    let token: String
    init(port: UInt16, token: String) { self.port = port; self.token = token }

    private func connectSocket() throws -> Int32 {
        if port == 0 { throw NSFileProviderError(.serverUnreachable) }
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        if fd < 0 { throw NSFileProviderError(.serverUnreachable) }
        var addr = sockaddr_in()
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr.s_addr = inet_addr("127.0.0.1")
        let r = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
        }
        if r != 0 { close(fd); throw NSFileProviderError(.serverUnreachable) }
        var tv = timeval(tv_sec: 120, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        return fd
    }

    private func readLine(_ fd: Int32) throws -> Data {
        var line = Data()
        var byte: UInt8 = 0
        while true {
            let n = read(fd, &byte, 1)
            if n <= 0 { throw NSFileProviderError(.serverUnreachable) }
            if byte == 10 { return line }
            line.append(byte)
        }
    }

    private func writeAll(_ fd: Int32, _ data: Data) -> Bool {
        data.withUnsafeBytes { raw in
            var off = 0
            while off < raw.count {
                let n = write(fd, raw.baseAddress! + off, raw.count - off)
                if n <= 0 { return false }
                off += n
            }
            return true
        }
    }

    /// Send one request (and a file's bytes after it, for create/modify); returns the reply
    /// header and the still-open socket (caller closes).
    func send(_ req: [String: Any], content: URL? = nil) throws -> ([String: Any], Int32) {
        var body = req
        body["token"] = token
        var file: FileHandle?
        if let content {
            let attrs = try FileManager.default.attributesOfItem(atPath: content.path)
            body["size"] = (attrs[.size] as? NSNumber)?.intValue ?? 0
            if let m = attrs[.modificationDate] as? Date { body["mtime"] = Int(m.timeIntervalSince1970) }
            file = try FileHandle(forReadingFrom: content)
        }
        defer { try? file?.close() }
        let fd = try connectSocket()
        do {
            var data = try JSONSerialization.data(withJSONObject: body)
            data.append(10)
            if !writeAll(fd, data) { throw NSFileProviderError(.serverUnreachable) }
            if let file {
                while true {
                    let chunk = file.readData(ofLength: 256 * 1024)
                    if chunk.isEmpty { break }
                    if !writeAll(fd, chunk) { throw NSFileProviderError(.serverUnreachable) }
                }
            }
            let line = try readLine(fd)
            guard let obj = try JSONSerialization.jsonObject(with: line) as? [String: Any] else {
                throw NSFileProviderError(.serverUnreachable)
            }
            if (obj["ok"] as? Bool) != true {
                throw AgentError(message: (obj["error"] as? String) ?? "error", missing: (obj["missing"] as? Bool) ?? false)
            }
            return (obj, fd)
        } catch {
            close(fd)
            throw error
        }
    }

    func call(_ req: [String: Any], content: URL? = nil) throws -> [String: Any] {
        let (obj, fd) = try send(req, content: content)
        close(fd)
        return obj
    }

    /// `fetch`: stream the content into a new temporary file.
    func fetch(_ id: String, into url: URL) throws -> [String: Any] {
        let (obj, fd) = try send(["op": "fetch", "id": id])
        defer { close(fd) }
        var remaining = (obj["size"] as? Int) ?? 0
        FileManager.default.createFile(atPath: url.path, contents: nil)
        let out = try FileHandle(forWritingTo: url)
        defer { try? out.close() }
        var buf = [UInt8](repeating: 0, count: 256 * 1024)
        while remaining > 0 {
            let n = read(fd, &buf, min(buf.count, remaining))
            if n <= 0 { throw NSFileProviderError(.serverUnreachable) }
            out.write(Data(buf[0..<n]))
            remaining -= n
        }
        return (obj["item"] as? [String: Any]) ?? [:]
    }
}

func mapError(_ e: Error, _ id: NSFileProviderItemIdentifier) -> Error {
    if let a = e as? AgentError {
        if a.missing { return NSError.fileProviderErrorForNonExistentItem(withIdentifier: id) }
        if a.message.contains("read-only") {
            return NSError(domain: NSCocoaErrorDomain, code: NSFileWriteNoPermissionError,
                           userInfo: [NSLocalizedDescriptionKey: a.message])
        }
        if a.message.contains("already exists") {
            return NSError(domain: NSCocoaErrorDomain, code: NSFileWriteFileExistsError,
                           userInfo: [NSLocalizedDescriptionKey: a.message])
        }
        return NSError(domain: NSCocoaErrorDomain, code: NSFileWriteUnknownError,
                       userInfo: [NSLocalizedDescriptionKey: a.message])
    }
    return e
}

func versionNumber(_ v: NSFileProviderItemVersion) -> Int {
    Int(String(decoding: v.contentVersion, as: UTF8.self)) ?? 0
}

func ident(_ s: String) -> NSFileProviderItemIdentifier { s == "root" ? .rootContainer : NSFileProviderItemIdentifier(s) }
func wire(_ i: NSFileProviderItemIdentifier) -> String { i == .rootContainer ? "root" : i.rawValue }

let offlineDecoration = NSFileProviderItemDecorationIdentifier("io.github.denisq.sdrive.fp.offline")

final class Item: NSObject, NSFileProviderItem, NSFileProviderItemDecorating {
    let d: [String: Any]
    init(_ d: [String: Any]) { self.d = d }
    var isDir: Bool { (d["dir"] as? Bool) ?? false }
    var itemIdentifier: NSFileProviderItemIdentifier { ident((d["id"] as? String) ?? "root") }
    var parentItemIdentifier: NSFileProviderItemIdentifier { ident((d["parent"] as? String) ?? "root") }
    var filename: String { (d["name"] as? String) ?? "?" }
    var contentType: UTType {
        isDir ? .folder : (UTType(filenameExtension: (filename as NSString).pathExtension) ?? .data)
    }
    var documentSize: NSNumber? { isDir ? nil : NSNumber(value: (d["size"] as? Int) ?? 0) }
    var contentModificationDate: Date? { Date(timeIntervalSince1970: Double((d["mtime"] as? Int) ?? 0)) }
    var creationDate: Date? { contentModificationDate }
    var itemVersion: NSFileProviderItemVersion {
        let v = Data(String((d["version"] as? Int) ?? 0).utf8)
        // The metadata version also changes when the item is made available offline or its
        // download state changes (its badge), without touching the content version.
        let m = (d["meta"] as? String).map { Data($0.utf8) } ?? v
        return NSFileProviderItemVersion(contentVersion: v, metadataVersion: m)
    }
    var pinned: Bool { (d["pinned"] as? Bool) ?? false }
    var onDisk: Bool { (d["downloaded"] as? Bool) ?? false }
    /// Make Available Offline = keep downloaded; Online Only = download when opened.
    var contentPolicy: NSFileProviderContentPolicy {
        switch (d["policy"] as? Int) ?? 0 {
        case 3: return .downloadEagerlyAndKeepDownloaded
        case 1: return .downloadLazily
        default: return .inherited
        }
    }
    /// Read by the Finder action rules in Info.plist.
    var userInfo: [AnyHashable: Any]? { ["pinned": pinned ? 1 : 0, "dir": isDir ? 1 : 0] }
    /// The green check: kept offline and on this Mac.
    var decorations: [NSFileProviderItemDecorationIdentifier]? {
        pinned && (isDir || onDisk) ? [offlineDecoration] : []
    }
    var writable: Bool { (d["writable"] as? Bool) ?? false }
    var capabilities: NSFileProviderItemCapabilities {
        var c: NSFileProviderItemCapabilities = isDir ? [.allowsReading, .allowsContentEnumerating] : [.allowsReading]
        if writable {
            c.formUnion([.allowsRenaming, .allowsReparenting, .allowsDeleting, .allowsTrashing])
            c.formUnion(isDir ? [.allowsAddingSubItems] : [.allowsWriting])
        }
        return c
    }
}

// Anchors are opaque strings from the agent ("<journal head>.<local seq>").
func anchorData(_ s: String) -> NSFileProviderSyncAnchor { NSFileProviderSyncAnchor(Data(s.utf8)) }
func anchorValue(_ a: NSFileProviderSyncAnchor) -> String { String(decoding: a.rawValue, as: UTF8.self) }
func anchorOf(_ v: Any?) -> String? {
    if let s = v as? String { return s }
    if let n = v as? Int { return String(n) }
    return nil
}

final class Enumerator: NSObject, NSFileProviderEnumerator {
    let container: NSFileProviderItemIdentifier
    let agent: Agent
    init(_ c: NSFileProviderItemIdentifier, _ a: Agent) { container = c; agent = a }
    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        if container == .workingSet || container == .trashContainer {
            observer.finishEnumerating(upTo: nil)
            return
        }
        do {
            let r = try agent.call(["op": "list", "id": wire(container)])
            let items = ((r["items"] as? [[String: Any]]) ?? []).map(Item.init)
            observer.didEnumerate(items)
            observer.finishEnumerating(upTo: nil)
        } catch {
            observer.finishEnumeratingWithError(mapError(error, container))
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        // Replicated providers report every change through the working set.
        guard container == .workingSet else {
            observer.finishEnumeratingChanges(upTo: anchor, moreComing: false)
            return
        }
        do {
            let r = try agent.call(["op": "changes", "since": anchorValue(anchor)])
            if (r["expired"] as? Bool) == true {
                observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
                return
            }
            let updated = ((r["updated"] as? [[String: Any]]) ?? []).map(Item.init)
            if !updated.isEmpty { observer.didUpdate(updated) }
            let deleted = ((r["deleted"] as? [String]) ?? []).map(ident)
            if !deleted.isEmpty { observer.didDeleteItems(withIdentifiers: deleted) }
            observer.finishEnumeratingChanges(upTo: anchorData(anchorOf(r["anchor"]) ?? anchorValue(anchor)), moreComing: false)
        } catch {
            observer.finishEnumeratingWithError(mapError(error, container))
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        let r = try? agent.call(["op": "anchor"])
        completionHandler(anchorOf(r?["anchor"]).map(anchorData))
    }
}

/// Collects the materialized set (what macOS has on disk) page by page.
final class MaterializedCollector: NSObject, NSFileProviderEnumerationObserver {
    let enumerator: NSFileProviderEnumerator
    let done: ([String]) -> Void
    var ids: [String] = []
    init(_ e: NSFileProviderEnumerator, done: @escaping ([String]) -> Void) { enumerator = e; self.done = done }
    func start(_ page: NSFileProviderPage) { enumerator.enumerateItems(for: self, startingAt: page) }
    func didEnumerate(_ updatedItems: [NSFileProviderItemProtocol]) {
        ids.append(contentsOf: updatedItems.map { wire($0.itemIdentifier) })
    }
    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        if let p = nextPage { start(p) } else { enumerator.invalidate(); done(ids) }
    }
    func finishEnumeratingWithError(_ error: Error) { enumerator.invalidate(); done(ids) }
}

@objc(SdriveFileProvider)
final class SdriveFileProvider: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction {
    let agent: Agent
    let domain: NSFileProviderDomain
    var collecting = false
    var collectAgain = false
    var collector: MaterializedCollector?

    required init(domain: NSFileProviderDomain) {
        let info = domain.userInfo ?? [:]
        agent = Agent(port: UInt16(truncatingIfNeeded: (info["port"] as? Int) ?? 0), token: (info["token"] as? String) ?? "")
        self.domain = domain
        super.init()
    }

    // Finder's context menu (actions declared in Info.plist).
    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier,
                       onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier],
                       completionHandler: @escaping (Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        let ids = itemIdentifiers.map(wire)
        DispatchQueue.global().async {
            do {
                switch actionIdentifier.rawValue {
                case "io.github.denisq.sdrive.fp.offline":
                    _ = try self.agent.call(["op": "pin", "ids": ids, "offline": true])
                case "io.github.denisq.sdrive.fp.online":
                    _ = try self.agent.call(["op": "pin", "ids": ids, "offline": false])
                case "io.github.denisq.sdrive.fp.link":
                    _ = try self.agent.call(["op": "ui", "kind": "link", "id": ids.first ?? "root"])
                case "io.github.denisq.sdrive.fp.versions":
                    _ = try self.agent.call(["op": "ui", "kind": "versions", "id": ids.first ?? "root"])
                default:
                    throw NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError)
                }
                completionHandler(nil)
            } catch {
                completionHandler(mapError(error, itemIdentifiers.first ?? .rootContainer))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    // What is on disk changed: tell the agent (for the "available offline" badge).
    func materializedItemsDidChange(completionHandler: @escaping () -> Void) {
        completionHandler()
        DispatchQueue.main.async { self.collectMaterialized() }
    }

    func collectMaterialized() {
        if collecting { collectAgain = true; return }
        guard let m = NSFileProviderManager(for: domain) else { return }
        collecting = true
        let c = MaterializedCollector(m.enumeratorForMaterializedItems()) { ids in
            DispatchQueue.global().async {
                _ = try? self.agent.call(["op": "materialized", "ids": ids])
                DispatchQueue.main.async {
                    self.collecting = false
                    self.collector = nil
                    if self.collectAgain { self.collectAgain = false; self.collectMaterialized() }
                }
            }
        }
        collector = c
        c.start(NSFileProviderPage(Data()))
    }

    func invalidate() {}

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        DispatchQueue.global().async {
            do {
                let r = try self.agent.call(["op": "item", "id": wire(identifier)])
                completionHandler(Item((r["item"] as? [String: Any]) ?? [:]), nil)
            } catch {
                completionHandler(nil, mapError(error, identifier))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?,
                       request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        DispatchQueue.global().async {
            let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            do {
                let d = try self.agent.fetch(wire(itemIdentifier), into: url)
                completionHandler(url, Item(d), nil)
            } catch {
                try? FileManager.default.removeItem(at: url)
                completionHandler(nil, nil, mapError(error, itemIdentifier))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
                    options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        DispatchQueue.global().async {
            let isDir = itemTemplate.contentType?.conforms(to: .folder) ?? false
            if let t = itemTemplate.contentType, t.conforms(to: .symbolicLink) {
                completionHandler(nil, [], false, NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError,
                                                          userInfo: [NSLocalizedDescriptionKey: "symbolic links are not synced"]))
                return
            }
            var content = url
            var emptyFile: URL?
            if !isDir && content == nil {
                let e = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
                FileManager.default.createFile(atPath: e.path, contents: Data())
                content = e
                emptyFile = e
            }
            defer { if let e = emptyFile { try? FileManager.default.removeItem(at: e) } }
            do {
                let r = try self.agent.call(["op": "create", "parent": wire(itemTemplate.parentItemIdentifier),
                                             "name": itemTemplate.filename, "dir": isDir],
                                            content: isDir ? nil : content)
                completionHandler(Item((r["item"] as? [String: Any]) ?? [:]), [], false, nil)
            } catch {
                completionHandler(nil, [], false, mapError(error, itemTemplate.parentItemIdentifier))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion, changedFields: NSFileProviderItemFields,
                    contents newContents: URL?, options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        DispatchQueue.global().async {
            // Trashed (if the system ever reparents to the trash): delete on the NAS, which puts it
            // in the Drive recycle bin.
            if changedFields.contains(.parentItemIdentifier) && item.parentItemIdentifier == .trashContainer {
                do {
                    _ = try self.agent.call(["op": "delete", "id": wire(item.itemIdentifier), "base": versionNumber(version)])
                    completionHandler(item, [], false, nil)
                } catch {
                    completionHandler(nil, [], false, mapError(error, item.itemIdentifier))
                }
                p.completedUnitCount = 1
                return
            }
            var req: [String: Any] = ["op": "modify", "id": wire(item.itemIdentifier), "base": versionNumber(version)]
            if changedFields.contains(.filename) { req["name"] = item.filename }
            if changedFields.contains(.parentItemIdentifier) { req["parent"] = wire(item.parentItemIdentifier) }
            let content = changedFields.contains(.contents) ? newContents : nil
            do {
                let r = try self.agent.call(req, content: content)
                let refetch = (r["refetch"] as? Bool) ?? false
                // Dates and other metadata are not stored on the NAS: report them as handled.
                completionHandler(Item((r["item"] as? [String: Any]) ?? [:]), [], refetch, nil)
            } catch {
                completionHandler(nil, [], false, mapError(error, item.itemIdentifier))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        let p = Progress(totalUnitCount: 1)
        DispatchQueue.global().async {
            do {
                _ = try self.agent.call(["op": "delete", "id": wire(identifier), "base": versionNumber(version)])
                completionHandler(nil)
            } catch {
                completionHandler(mapError(error, identifier))
            }
            p.completedUnitCount = 1
        }
        return p
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        Enumerator(containerItemIdentifier, agent)
    }
}
