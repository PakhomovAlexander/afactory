// An owner starts one persistent supervisor for a private, fixed-size disk image.
// The request mode relays the AF controller protocol to its local Unix socket.
#if os(macOS) && arch(arm64)
import CryptoKit
import Darwin
import Foundation
import Security
import Virtualization

private enum Refused: Error { case invalid }

private func require(_ condition: Bool) throws {
    guard condition else { throw Refused.invalid }
}

private func digest(_ data: Data) -> String {
    "sha256:" + SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
}

private func validDigest(_ value: String) -> Bool {
    value.count == 71 && value.hasPrefix("sha256:") &&
        value.dropFirst(7).utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
}

private struct Spec: Codable, Equatable {
    struct Footprint: Codable, Equatable {
        let instances: UInt32
        let vcpu: UInt32
        let ramGiB: UInt32
        let diskGiB: UInt32
    }

    let host: String
    let policy: String
    let footprint: Footprint
    let image_digest: String
    let image_build: String
    let hardware_model_digest: String
    let guest_disk_bytes: UInt64
    let auxiliary_bytes: UInt64
    let staging_bytes: UInt64
    let owner_headroom_bytes: UInt64
    var storage_identity: String?

    var diskBytes: UInt64 { UInt64(footprint.diskGiB) << 30 }
    var ramBytes: UInt64 { UInt64(footprint.ramGiB) << 30 }
}

private struct Request: Decodable {
    struct Command: Decodable {
        enum Kind: String, Decodable { case check, ensure, observe, verify, stop }
        let kind: Kind
        let allocation: String?
        let spec: Spec?
        let image: String?
        let storage: String?
        let guest: String?
        let boot_digest: String?
    }

    let schema: String
    let command: Command
}

private struct Record: Codable {
    let schema: String
    let allocation: String
    let spec: Spec
    let identifier: Data
    var installed: Bool
    var released: Bool

    var guest: String { digest(identifier) }
}

private struct GuestEvidence: Decodable {
    let nonce: String
    let boot: String
    let os: String
    let arch: String
    let runtime: String
}

private struct GuestProof: Encodable {
    let id: String
    let os: String
    let arch: String
    let runtime: String
}

private struct Observation: Encodable {
    let allocation: String
    let guest: String
    let host: String
    let policy: String
    let storage_identity: String
    let image_digest: String
    let hardware_model_digest: String
    let vcpu: UInt32
    let ram_bytes: UInt64
    let guest_disk_bytes: UInt64
    let auxiliary_bytes: UInt64
    let staging_bytes: UInt64
    let disk_used_bytes: UInt64
    let running: Bool
    let released: Bool
    let session: GuestProof?

    func encode(to encoder: Encoder) throws {
        enum Key: String, CodingKey {
            case allocation, guest, host, policy, storage_identity, image_digest
            case hardware_model_digest, vcpu, ram_bytes, guest_disk_bytes, auxiliary_bytes
            case staging_bytes, disk_used_bytes, running, released, session
        }
        var fields = encoder.container(keyedBy: Key.self)
        try fields.encode(allocation, forKey: .allocation)
        try fields.encode(guest, forKey: .guest)
        try fields.encode(host, forKey: .host)
        try fields.encode(policy, forKey: .policy)
        try fields.encode(storage_identity, forKey: .storage_identity)
        try fields.encode(image_digest, forKey: .image_digest)
        try fields.encode(hardware_model_digest, forKey: .hardware_model_digest)
        try fields.encode(vcpu, forKey: .vcpu)
        try fields.encode(ram_bytes, forKey: .ram_bytes)
        try fields.encode(guest_disk_bytes, forKey: .guest_disk_bytes)
        try fields.encode(auxiliary_bytes, forKey: .auxiliary_bytes)
        try fields.encode(staging_bytes, forKey: .staging_bytes)
        try fields.encode(disk_used_bytes, forKey: .disk_used_bytes)
        try fields.encode(running, forKey: .running)
        try fields.encode(released, forKey: .released)
        try fields.encode(session, forKey: .session)
    }
}

private struct Reply: Encodable {
    struct Outcome: Encodable {
        let kind: String
        var spec: Spec?
        var observation: Observation?
    }
    let schema = "af/mac-supervisor-response@1"
    let outcome: Outcome
}

private func metadata(_ path: String) throws -> stat {
    var info = stat()
    try require(lstat(path, &info) == 0)
    return info
}

private func canonical(_ path: String) throws -> String {
    let url = URL(fileURLWithPath: path).resolvingSymlinksInPath().standardizedFileURL
    try require(path.hasPrefix("/") && url.path == path)
    return path
}

private func sync(_ path: String) throws {
    let fd = open(path, O_RDONLY | O_NOFOLLOW)
    try require(fd >= 0)
    defer { close(fd) }
    try require(fsync(fd) == 0)
}

private func privateDirectory(_ path: String) throws {
    _ = try canonical(path)
    let info = try metadata(path)
    try require(info.st_mode & S_IFMT == S_IFDIR && info.st_uid == geteuid() &&
                info.st_mode & 0o077 == 0)
}

private func capture(_ program: String, _ args: [String], limit: Int) throws -> Data {
    let process = Process()
    let pipe = Pipe()
    process.executableURL = URL(fileURLWithPath: program)
    process.arguments = args
    process.standardOutput = pipe
    process.standardError = FileHandle.nullDevice
    process.standardInput = FileHandle.nullDevice
    process.environment = [
        "TMPDIR": ProcessInfo.processInfo.environment["TMPDIR"] ?? "/var/empty",
        "LC_ALL": "C",
    ]
    try process.run()
    let fd = pipe.fileHandleForReading.fileDescriptor
    let flags = fcntl(fd, F_GETFL)
    try require(flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0)
    let deadline = DispatchTime.now() + .milliseconds(1200)
    defer {
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
    }
    var output = Data()
    var buffer = [UInt8](repeating: 0, count: 4096)
    var ended = false
    while DispatchTime.now() < deadline {
        let count = Darwin.read(fd, &buffer, buffer.count)
        if count > 0 {
            try require(output.count + count <= limit)
            output.append(contentsOf: buffer.prefix(count))
        } else if count == 0 {
            ended = true
            if !process.isRunning { break }
        } else {
            try require(errno == EAGAIN || errno == EINTR)
        }
        if count <= 0 { usleep(5_000) }
    }
    try require(ended && !process.isRunning && process.terminationStatus == 0)
    return output
}

private struct ImageFile: Equatable {
    let device: dev_t
    let inode: ino_t
    let size: off_t
    let changeSeconds: Int
    let changeNanoseconds: Int

    init(path: String) throws {
        let info = try metadata(path)
        try require(info.st_mode & S_IFMT == S_IFREG && info.st_size > 0 &&
                    info.st_mode & 0o022 == 0)
        device = info.st_dev
        inode = info.st_ino
        size = info.st_size
        changeSeconds = info.st_ctimespec.tv_sec
        changeNanoseconds = info.st_ctimespec.tv_nsec
    }
}

private struct Volume {
    let backing: String
    let mount: String
    let scratch: String

    // Match the mount to its preallocated backing image and account for that image's
    // complete physical charge, including filesystem overhead and any retained guest data.
    func inspect() throws -> (identity: String, bytes: UInt64, free: UInt64) {
        let info = try metadata(backing)
        try require(info.st_mode & S_IFMT == S_IFREG && info.st_nlink == 1 &&
                    info.st_uid == geteuid() && info.st_mode & 0o077 == 0 &&
                    info.st_size > 0 && info.st_blocks > 0)
        let bytes = UInt64(info.st_blocks) * 512
        try require(bytes >= UInt64(info.st_size))
        let output = try capture("/usr/bin/hdiutil", ["info", "-plist"], limit: 1 << 20)
        let plist = try PropertyListSerialization.propertyList(from: output, format: nil)
        let images = (plist as? [String: Any])?["images"] as? [[String: Any]] ?? []
        let linked = images.contains { image in
            image["image-path"] as? String == backing &&
                (image["system-entities"] as? [[String: Any]] ?? []).contains {
                    $0["mount-point"] as? String == mount
                }
        }
        try require(linked)
        var fs = statfs()
        try require(statfs(mount, &fs) == 0 && fs.f_bsize > 0 &&
                    fs.f_blocks * UInt64(fs.f_bsize) <= UInt64(info.st_size))
        let mountInfo = try metadata(mount)
        let scratchInfo = try metadata(scratch)
        try require(mountInfo.st_dev != info.st_dev && mountInfo.st_dev == scratchInfo.st_dev)
        let identity = digest(Data(
            "\(backing):\(info.st_dev):\(info.st_ino):\(info.st_size):\(mount)".utf8
        ))
        return (identity, bytes, fs.f_bavail * UInt64(fs.f_bsize))
    }
}

@available(macOS 12.0, *)
@MainActor
private final class Supervisor {
    private let image: String
    private let imageDigest: String
    private let imageBuild: String
    private let imageFile: ImageFile
    private let storage: String
    private let volume: Volume
    private let executableDigest: String
    private let host: String
    private let requirements: VZMacOSConfigurationRequirements
    private let guestProbe: String?
    private var machine: VZVirtualMachine?
    private var transition = false
    private var generation = UUID().uuidString

    private var guest: String { volume.mount + "/guest" }
    private var recordPath: String { guest + "/record.json" }
    private var disk: String { guest + "/disk.raw" }
    private var auxiliary: String { guest + "/auxiliary" }

    init(image: String, digest expected: String, storage: String, backing: String,
         mount: String, host: String, guestProbe: String?) async throws {
        self.image = try canonical(image)
        imageDigest = expected
        imageFile = try ImageFile(path: image)
        self.storage = try canonical(storage)
        try require(try canonical(backing) == storage + "/af-mac-slot.dmg")
        try privateDirectory(mount)
        let scratch = mount + "/scratch"
        try privateDirectory(scratch)
        try require(ProcessInfo.processInfo.environment["TMPDIR"] == scratch)
        volume = Volume(backing: backing, mount: mount, scratch: scratch)
        guard let executable = Bundle.main.executableURL else { throw Refused.invalid }
        executableDigest = digest(try Data(contentsOf: executable, options: [.mappedIfSafe]))
        self.host = host
        self.guestProbe = try guestProbe.map(canonical)
        let entitlement = SecTaskCreateFromSelf(nil).flatMap {
            SecTaskCopyValueForEntitlement($0, "com.apple.security.virtualization" as CFString, nil)
        } as? Bool
        try require(VZVirtualMachine.isSupported && entitlement == true && validDigest(expected))
        let handle = try FileHandle(forReadingFrom: URL(fileURLWithPath: image))
        defer { try? handle.close() }
        var hash = SHA256()
        while let data = try handle.read(upToCount: 1 << 20), !data.isEmpty {
            hash.update(data: data)
        }
        let actual = "sha256:" + hash.finalize().map { String(format: "%02x", $0) }.joined()
        try require(actual == expected)
        let restore: VZMacOSRestoreImage = try await withCheckedThrowingContinuation { result in
            VZMacOSRestoreImage.load(from: URL(fileURLWithPath: image)) { result.resume(with: $0) }
        }
        guard let supported = restore.mostFeaturefulSupportedConfiguration else { throw Refused.invalid }
        try require(try ImageFile(path: image) == imageFile)
        imageBuild = restore.buildVersion
        requirements = supported
        _ = try volume.inspect()
    }

    private func checked(_ command: Request.Command) throws -> Spec {
        guard var spec = command.spec else { throw Refused.invalid }
        try require(command.image == image && command.storage == storage && spec.host == host &&
                    spec.image_digest == imageDigest && spec.image_build == imageBuild &&
                    validDigest(spec.policy) &&
                    spec.hardware_model_digest == digest(requirements.hardwareModel.dataRepresentation))
        try require(try ImageFile(path: image) == imageFile)
        let cpu = Int(spec.footprint.vcpu)
        let host = ProcessInfo.processInfo
        // Leave CPU and memory for the owner, VZ services and networking.
        try require(cpu < host.activeProcessorCount &&
                    host.physicalMemory > spec.ramBytes &&
                    host.physicalMemory - spec.ramBytes >= 2 << 30)
        try require(spec.footprint.instances == 1 &&
                    cpu >= max(requirements.minimumSupportedCPUCount,
                               VZVirtualMachineConfiguration.minimumAllowedCPUCount) &&
                    cpu <= VZVirtualMachineConfiguration.maximumAllowedCPUCount &&
                    spec.ramBytes >= max(requirements.minimumSupportedMemorySize,
                                         VZVirtualMachineConfiguration.minimumAllowedMemorySize) &&
                    spec.ramBytes <= VZVirtualMachineConfiguration.maximumAllowedMemorySize)
        try require(spec.guest_disk_bytes > 0 && spec.auxiliary_bytes > 0 && spec.staging_bytes > 0 &&
                    spec.guest_disk_bytes < spec.diskBytes && spec.auxiliary_bytes < spec.diskBytes &&
                    spec.staging_bytes < spec.diskBytes &&
                    spec.guest_disk_bytes + spec.auxiliary_bytes + spec.staging_bytes == spec.diskBytes)
        let current = try volume.inspect()
        let identity = binding(current.identity)
        try require(current.bytes <= spec.diskBytes &&
                    (spec.storage_identity == nil || spec.storage_identity == identity))
        spec.storage_identity = identity
        return spec
    }

    private func binding(_ volumeIdentity: String) -> String {
        digest(Data("\(volumeIdentity):\(executableDigest)".utf8))
    }

    private func releasedDirectory(_ allocation: String) throws -> String {
        try require(validDigest(allocation))
        return volume.mount + "/released-" + String(allocation.dropFirst(7))
    }

    private func readRecord(in directoryPath: String) throws -> Record? {
        var directory = stat()
        if lstat(directoryPath, &directory) != 0 {
            try require(errno == ENOENT)
            return nil
        }
        try privateDirectory(directoryPath)
        try require(directory.st_dev == metadata(volume.mount).st_dev)
        let recordPath = directoryPath + "/record.json"
        var info = stat()
        if lstat(recordPath, &info) != 0 {
            try require(errno == ENOENT)
            return nil
        }
        try require(info.st_mode & S_IFMT == S_IFREG && info.st_size <= 8192)
        let bytes = try Data(contentsOf: URL(fileURLWithPath: recordPath))
        let record = try JSONDecoder().decode(Record.self, from: bytes)
        try require(record.schema == "af/mac-native-slot@1" && validDigest(record.allocation))
        return record
    }

    private func releasedRecord(_ allocation: String) throws -> Record? {
        let directory = try releasedDirectory(allocation)
        guard let record = try readRecord(in: directory) else {
            // A missing record in an existing archive is corrupt, not a fresh slot.
            var info = stat()
            try require(lstat(directory, &info) != 0 && errno == ENOENT)
            return nil
        }
        try require(record.allocation == allocation && record.released)
        return record
    }

    private func writeRecord(_ record: Record) throws {
        try JSONEncoder().encode(record).write(to: URL(fileURLWithPath: recordPath), options: .atomic)
        try sync(recordPath)
        try sync(guest)
    }

    private func configure(_ record: Record) throws -> VZVirtualMachine {
        let platform = VZMacPlatformConfiguration()
        guard let identifier = VZMacMachineIdentifier(dataRepresentation: record.identifier)
        else { throw Refused.invalid }
        platform.machineIdentifier = identifier
        platform.hardwareModel = requirements.hardwareModel
        let auxiliaryURL = URL(fileURLWithPath: auxiliary)
        if record.installed {
            platform.auxiliaryStorage = VZMacAuxiliaryStorage(contentsOf: auxiliaryURL)
        } else {
            platform.auxiliaryStorage = try VZMacAuxiliaryStorage(
                creatingStorageAt: auxiliaryURL, hardwareModel: requirements.hardwareModel,
                options: [.allowOverwrite]
            )
            let fd = open(disk, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0o600)
            try require(fd >= 0)
            defer { close(fd) }
            try require(ftruncate(fd, off_t(record.spec.guest_disk_bytes)) == 0 && fsync(fd) == 0)
        }
        let aux = try metadata(auxiliary)
        let diskInfo = try metadata(disk)
        try require(aux.st_mode & S_IFMT == S_IFREG &&
                    UInt64(aux.st_size) <= record.spec.auxiliary_bytes &&
                    diskInfo.st_mode & S_IFMT == S_IFREG &&
                    UInt64(diskInfo.st_size) == record.spec.guest_disk_bytes)
        let config = VZVirtualMachineConfiguration()
        config.platform = platform
        config.bootLoader = VZMacOSBootLoader()
        config.cpuCount = Int(record.spec.footprint.vcpu)
        config.memorySize = record.spec.ramBytes
        let attachment = try VZDiskImageStorageDeviceAttachment(
            url: URL(fileURLWithPath: disk), readOnly: false
        )
        config.storageDevices = [VZVirtioBlockDeviceConfiguration(attachment: attachment)]
        let network = VZVirtioNetworkDeviceConfiguration()
        network.attachment = VZNATNetworkDeviceAttachment()
        config.networkDevices = [network]
        try config.validate()
        return VZVirtualMachine(configuration: config)
    }

    private func ensure(_ command: Request.Command) throws {
        guard let allocation = command.allocation, validDigest(allocation) else { throw Refused.invalid }
        let spec = try checked(command)
        try require(try releasedRecord(allocation) == nil)
        let record: Record
        if let existing = try readRecord(in: guest) {
            try require(existing.allocation == allocation && existing.spec == spec && !existing.released &&
                        (command.guest == nil || command.guest == existing.guest))
            record = existing
        } else {
            try require(command.guest == nil && machine == nil && !transition)
            try require(try volume.inspect().free >= spec.guest_disk_bytes + spec.auxiliary_bytes)
            if mkdir(guest, 0o700) != 0 { try require(errno == EEXIST) }
            try privateDirectory(guest)
            try require(FileManager.default.contentsOfDirectory(atPath: guest).isEmpty)
            try sync(volume.mount)
            record = Record(
                schema: "af/mac-native-slot@1", allocation: allocation, spec: spec,
                identifier: VZMacMachineIdentifier().dataRepresentation,
                installed: false, released: false
            )
            try writeRecord(record)
        }
        guard !transition && machine?.state != .running else { return }
        try require(machine == nil || machine?.state == .stopped || machine?.state == .error)
        machine = nil
        let vm = try configure(record)
        machine = vm
        transition = true
        generation = UUID().uuidString
        Task {
            defer { transition = false }
            do {
                if !record.installed {
                    let installer = VZMacOSInstaller(
                        virtualMachine: vm, restoringFromImageAt: URL(fileURLWithPath: image)
                    )
                    try await installer.install()
                    try sync(disk)
                    try sync(auxiliary)
                    var installed = record
                    installed.installed = true
                    try writeRecord(installed)
                }
                try await vm.start()
            } catch {
                // Inspect reports unavailable until another explicit application reconciles.
                fputs("Mac guest install or boot failed\n", stderr)
            }
        }
    }

    private func observe(_ record: Record, bootDigest: String? = nil) throws -> Observation {
        let spec = record.spec
        let current = try volume.inspect()
        let identity = binding(current.identity)
        try require(identity == spec.storage_identity && current.bytes <= spec.diskBytes)
        if !record.released {
            let diskInfo = try metadata(disk)
            let aux = try metadata(auxiliary)
            try require(diskInfo.st_mode & S_IFMT == S_IFREG && aux.st_mode & S_IFMT == S_IFREG &&
                        UInt64(diskInfo.st_size) == spec.guest_disk_bytes &&
                        UInt64(aux.st_size) <= spec.auxiliary_bytes)
        }
        let running = record.installed && !record.released && !transition && machine?.state == .running
        var proof: GuestProof?
        if running, let guestProbe {
            // The owner pins a live probe for this guest. It must verify the guest boot,
            // runtime bytes and its own fresh challenge over a guest-authenticated transport.
            let nonce = UUID().uuidString
            if let data = try? capture(guestProbe, [record.guest, nonce], limit: 4096),
               let current = try? JSONDecoder().decode(GuestEvidence.self, from: data),
               current.nonce == nonce, UUID(uuidString: current.boot) != nil,
               current.os == "macos", current.arch == "aarch64", validDigest(current.runtime),
               bootDigest == nil || bootDigest == digest(Data(current.boot.lowercased().utf8)) {
                proof = GuestProof(
                    id: digest(Data("\(generation):\(current.boot)".utf8)),
                    os: current.os, arch: current.arch, runtime: current.runtime
                )
            }
        }
        return Observation(
            allocation: record.allocation, guest: record.guest, host: spec.host,
            policy: spec.policy, storage_identity: identity,
            image_digest: spec.image_digest, hardware_model_digest: spec.hardware_model_digest,
            vcpu: spec.footprint.vcpu, ram_bytes: spec.ramBytes, guest_disk_bytes: spec.guest_disk_bytes,
            auxiliary_bytes: spec.auxiliary_bytes, staging_bytes: spec.staging_bytes,
            disk_used_bytes: current.bytes, running: running, released: record.released, session: proof
        )
    }

    private func finishRelease(_ record: Record) throws {
        try require(record.released && machine == nil)
        // The stopped record is durable before unlinking anything. Replay can finish either
        // unlink, or find the exact release record after the atomic move out of the slot.
        try sync(recordPath)
        try sync(guest)
        let files = try FileManager.default.contentsOfDirectory(atPath: guest)
        try require(files.allSatisfy { ["record.json", "disk.raw", "auxiliary"].contains($0) })
        for path in [disk, auxiliary] {
            var info = stat()
            if lstat(path, &info) == 0 {
                try require(info.st_mode & S_IFMT == S_IFREG && unlink(path) == 0)
            } else {
                try require(errno == ENOENT)
            }
        }
        try sync(guest)
        let archive = try releasedDirectory(record.allocation)
        try require(rename(guest, archive) == 0)
        try sync(volume.mount)
    }

    func reply(_ data: Data) async -> Data {
        let outcome: Reply.Outcome
        do {
            let request = try JSONDecoder().decode(Request.self, from: data)
            try require(request.schema == "af/mac-supervisor-request@2")
            let command = request.command
            switch command.kind {
            case .check:
                let spec = try checked(command)
                try require(try readRecord(in: guest) == nil && machine == nil && !transition)
                let current = try volume.inspect()
                try require(current.free >= spec.guest_disk_bytes + spec.auxiliary_bytes)
                outcome = .init(kind: "ready", spec: spec)
            case .ensure:
                try ensure(command)
                outcome = .init(kind: "accepted")
            case .observe:
                guard let allocation = command.allocation else { throw Refused.invalid }
                if let record = try releasedRecord(allocation) {
                    outcome = .init(kind: "observed", observation: try observe(record))
                    break
                }
                guard let record = try readRecord(in: guest), record.allocation == allocation,
                      !record.released else { throw Refused.invalid }
                outcome = .init(kind: "observed", observation: try observe(record))
            case .verify:
                guard let allocation = command.allocation, let bootDigest = command.boot_digest,
                      validDigest(bootDigest), let record = try readRecord(in: guest),
                      record.allocation == allocation, !record.released else { throw Refused.invalid }
                let observation = try observe(record, bootDigest: bootDigest)
                try require(observation.session != nil)
                outcome = .init(kind: "observed", observation: observation)
            case .stop:
                guard let allocation = command.allocation else { throw Refused.invalid }
                if let record = try releasedRecord(allocation) {
                    try require(record.guest == command.guest)
                    try sync(volume.mount)
                    outcome = .init(kind: "accepted")
                    break
                }
                guard var record = try readRecord(in: guest), record.allocation == allocation,
                      record.guest == command.guest, !transition
                else { throw Refused.invalid }
                let current = try volume.inspect()
                try require(binding(current.identity) == record.spec.storage_identity &&
                            current.bytes <= record.spec.diskBytes)
                if !record.released {
                    transition = true
                    defer { transition = false }
                    if let vm = machine, vm.state != .stopped && vm.state != .error {
                        if vm.canRequestStop { try vm.requestStop() }
                        outcome = .init(kind: "accepted")
                        break
                    }
                    machine = nil
                    try sync(disk)
                    try sync(auxiliary)
                    record.released = true
                    try writeRecord(record)
                }
                try finishRelease(record)
                outcome = .init(kind: "accepted")
            }
        } catch {
            outcome = .init(kind: "unavailable")
        }
        return (try? JSONEncoder().encode(Reply(outcome: outcome))) ?? Data()
    }
}

private func address<T>(_ path: String, _ body: (UnsafePointer<sockaddr>, socklen_t) -> T) throws -> T {
    var local = sockaddr_un()
    local.sun_family = sa_family_t(AF_UNIX)
    let pathBytes = path.utf8CString
    try require(path.hasPrefix("/") && pathBytes.count <= MemoryLayout.size(ofValue: local.sun_path))
    withUnsafeMutableBytes(of: &local.sun_path) { destination in
        pathBytes.withUnsafeBytes { destination.copyBytes(from: $0) }
    }
    let size = socklen_t(MemoryLayout<sockaddr_un>.size)
    local.sun_len = UInt8(size)
    return withUnsafePointer(to: &local) { pointer in
        pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { body($0, size) }
    }
}

private func readBounded(_ fd: Int32) throws -> Data {
    var result = Data()
    var buffer = [UInt8](repeating: 0, count: 8193)
    while true {
        let count = read(fd, &buffer, buffer.count)
        if count == 0 { return result }
        if count == -1 && errno == EINTR { continue }
        try require(count > 0 && result.count + count <= 8192)
        result.append(contentsOf: buffer.prefix(count))
    }
}

private func sendAll(_ fd: Int32, _ bytes: Data) throws {
    try bytes.withUnsafeBytes { buffer in
        guard let base = buffer.baseAddress else { return }
        var offset = 0
        while offset < buffer.count {
            let written = write(fd, base + offset, buffer.count - offset)
            if written == -1 && errno == EINTR { continue }
            try require(written > 0)
            offset += written
        }
    }
}

private func privateSocket(_ fd: Int32) throws {
    var noSignal: Int32 = 1
    var timeout = timeval(tv_sec: 4, tv_usec: 0)
    try require(setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSignal, 4) == 0 &&
                setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
                           socklen_t(MemoryLayout<timeval>.size)) == 0 &&
                setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout,
                           socklen_t(MemoryLayout<timeval>.size)) == 0)
}

@main
private enum Entry {
    @available(macOS 12.0, *)
    static func main() async {
        do {
            let args = CommandLine.arguments
            try require(args.count >= 3)
            try privateDirectory(URL(fileURLWithPath: args[2]).deletingLastPathComponent().path)
            let fd = socket(AF_UNIX, SOCK_STREAM, 0)
            try require(fd >= 0)
            defer { close(fd) }
            if args[1] == "request" {
                try require(args.count == 3)
                let socketInfo = try metadata(args[2])
                try require(socketInfo.st_mode & S_IFMT == S_IFSOCK && socketInfo.st_uid == geteuid())
                try privateSocket(fd)
                try require(try address(args[2]) { connect(fd, $0, $1) } == 0)
                try sendAll(fd, readBounded(STDIN_FILENO))
                try require(shutdown(fd, SHUT_WR) == 0)
                try sendAll(STDOUT_FILENO, readBounded(fd))
            } else {
                try require(args[1] == "serve" && (9...10).contains(args.count))
                _ = umask(0o077)
                let lock = open(args[6], O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
                try require(lock >= 0)
                defer { close(lock) }
                try require(flock(lock, LOCK_EX | LOCK_NB) == 0)
                let supervisor = try await Supervisor(
                    image: args[3], digest: args[4], storage: args[5], backing: args[6],
                    mount: args[7], host: args[8], guestProbe: args.count == 10 ? args[9] : nil
                )
                if let old = try? metadata(args[2]) {
                    try require(old.st_mode & S_IFMT == S_IFSOCK && old.st_uid == geteuid())
                    let probe = socket(AF_UNIX, SOCK_STREAM, 0)
                    try require(probe >= 0)
                    defer { close(probe) }
                    try require(try address(args[2]) { connect(probe, $0, $1) } == -1 &&
                                errno == ECONNREFUSED)
                    try require(unlink(args[2]) == 0)
                }
                try require(try address(args[2]) { bind(fd, $0, $1) } == 0)
                try require(listen(fd, 4) == 0)
                await Task.detached {
                    while true {
                        let client = accept(fd, nil, nil)
                        if client < 0 && errno == EINTR { continue }
                        if client < 0 { return }
                        defer { close(client) }
                        do {
                            var uid: uid_t = 0
                            var gid: gid_t = 0
                            try require(getpeereid(client, &uid, &gid) == 0 && uid == geteuid())
                            try privateSocket(client)
                            let response = await supervisor.reply(try readBounded(client))
                            try sendAll(client, response)
                        } catch {
                            // Abandoned or invalid clients do not terminate the guest.
                        }
                    }
                }.value
            }
        } catch {
            fputs("Mac allocation supervisor unavailable\n", stderr)
            exit(1)
        }
    }
}
#endif
