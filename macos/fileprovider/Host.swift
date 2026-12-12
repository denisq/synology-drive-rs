// sdrive-fp-host: registers sdrive's on-demand folders with macOS (runs inside sdrive.app).
// usage: sdrive-fp-host add <id> <display name> <port> <token>
//        sdrive-fp-host remove <id> | signal <id> | list
//        sdrive-fp-host evict <id> <item id>   (remove the downloaded copy; a folder: everything in it)
import FileProvider

let args = CommandLine.arguments
func fail(_ s: String) -> Never { FileHandle.standardError.write(Data((s + "\n").utf8)); exit(1) }
guard args.count >= 2 else { fail("usage: sdrive-fp-host add|remove|signal|list …") }
let sem = DispatchSemaphore(value: 0)
var code: Int32 = 0
func done(_ e: Error?, _ what: String) {
    if let e { FileHandle.standardError.write(Data("\(what): \(e)\n".utf8)); code = 1 } else { print("\(what): ok") }
    sem.signal()
}
switch args[1] {
case "add":
    guard args.count == 6, let port = Int(args[4]) else { fail("usage: sdrive-fp-host add <id> <name> <port> <token>") }
    let d = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(args[2]), displayName: args[3])
    // "-": read the token from stdin (keeps it out of process listings).
    let token = args[5] == "-" ? (readLine() ?? "") : args[5]
    d.userInfo = ["port": port, "token": token]
    // Finder's "Move to Trash" moves the item to this Mac's Trash; for us that is a delete,
    // which puts the NAS copy in the Drive recycle bin. Put Back restores it (a create).
    d.supportsSyncingTrash = false
    NSFileProviderManager.add(d) { done($0, "add") }
case "remove":
    guard args.count == 3 else { fail("usage: sdrive-fp-host remove <id>") }
    let d = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(args[2]), displayName: args[2])
    NSFileProviderManager.remove(d) { done($0, "remove") }
case "signal":
    guard args.count == 3 else { fail("usage: sdrive-fp-host signal <id>") }
    let d = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(args[2]), displayName: args[2])
    guard let m = NSFileProviderManager(for: d) else { fail("no such domain") }
    m.signalEnumerator(for: .workingSet) { done($0, "signal") }
case "evict":
    guard args.count == 4 else { fail("usage: sdrive-fp-host evict <id> <item id>") }
    let d = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(args[2]), displayName: args[2])
    guard let m = NSFileProviderManager(for: d) else { fail("no such domain") }
    let item = args[3] == "root" ? NSFileProviderItemIdentifier.rootContainer : NSFileProviderItemIdentifier(args[3])
    m.evictItem(identifier: item) { done($0, "evict") }
case "list":
    NSFileProviderManager.getDomainsWithCompletionHandler { domains, e in
        for d in domains { print("\(d.identifier.rawValue)\t\(d.displayName)") }
        done(e, "list")
    }
default:
    fail("unknown command \(args[1])")
}
_ = sem.wait(timeout: .now() + 60)
exit(code)
