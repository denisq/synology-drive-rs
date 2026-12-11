// sdrive's File Provider extension: on-demand files for a NAS folder.
//
// Deliberately thin. Every question goes to the sdrive agent on 127.0.0.1 (port and token come
// from the domain's userInfo; see src/fileprovider.rs for the protocol). The agent talks to the
// NAS, so this sandboxed process never needs the Local Network permission that blocks the
// official client's extension. Milestone 1 is read-only: browse, open (download on demand),
// free up space (evict).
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

    /// Send one request; returns the reply header and the still-open socket (caller closes).
    func send(_ req: [String: Any]) throws -> ([String: Any], Int32) {
        var body = req
        body["token"] = token
        let fd = try connectSocket()
        do {
            var data = try JSONSerialization.data(withJSONObject: body)
            data.append(10)
            let ok = data.withUnsafeBytes { write(fd, $0.baseAddress, data.count) == data.count }
            if !ok { throw NSFileProviderError(.serverUnreachable) }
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

    func call(_ req: [String: Any]) throws -> [String: Any] {
        let (obj, fd) = try send(req)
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
        return a.missing ? NSError.fileProviderErrorForNonExistentItem(withIdentifier: id) : NSFileProviderError(.serverUnreachable)
    }
    return e
}

func ident(_ s: String) -> NSFileProviderItemIdentifier { s == "root" ? .rootContainer : NSFileProviderItemIdentifier(s) }
func wire(_ i: NSFileProviderItemIdentifier) -> String { i == .rootContainer ? "root" : i.rawValue }

final class Item: NSObject, NSFileProviderItem {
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
        return NSFileProviderItemVersion(contentVersion: v, metadataVersion: v)
    }
    var capabilities: NSFileProviderItemCapabilities {
        isDir ? [.allowsReading, .allowsContentEnumerating] : [.allowsReading]
    }
}

func anchorData(_ n: Int) -> NSFileProviderSyncAnchor { NSFileProviderSyncAnchor(Data(String(n).utf8)) }
func anchorValue(_ a: NSFileProviderSyncAnchor) -> Int { Int(String(decoding: a.rawValue, as: UTF8.self)) ?? 0 }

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
            observer.finishEnumeratingChanges(upTo: anchorData((r["anchor"] as? Int) ?? anchorValue(anchor)), moreComing: false)
        } catch {
            observer.finishEnumeratingWithError(mapError(error, container))
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        let r = try? agent.call(["op": "anchor"])
        completionHandler((r?["anchor"] as? Int).map(anchorData))
    }
}

@objc(SdriveFileProvider)
final class SdriveFileProvider: NSObject, NSFileProviderReplicatedExtension {
    let agent: Agent

    required init(domain: NSFileProviderDomain) {
        let info = domain.userInfo ?? [:]
        agent = Agent(port: UInt16(truncatingIfNeeded: (info["port"] as? Int) ?? 0), token: (info["token"] as? String) ?? "")
        super.init()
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

    // Milestone 1 is read-only: the items do not offer writing, so these are not expected.
    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
                    options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil, [], false, NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
        return Progress()
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion, changedFields: NSFileProviderItemFields,
                    contents newContents: URL?, options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil, [], false, NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
        return Progress()
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        completionHandler(NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError))
        return Progress()
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        Enumerator(containerItemIdentifier, agent)
    }
}
