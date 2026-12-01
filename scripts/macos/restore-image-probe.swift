// Read metadata from an owner-pinned local IPSW. This tool does not start a VM.
#if os(macOS) && arch(arm64)
import CryptoKit
import Darwin
import Foundation
import Virtualization

private struct Requirements: Encodable {
    let build: String
    let hardware_model_digest: String
    let minimum_vcpu: Int
    let minimum_ram_bytes: UInt64
    let maximum_vcpu: Int
    let maximum_ram_bytes: UInt64
}

private enum ProbeError: Error {
    case input
    case digestMismatch
    case unsupported
}

private func hexDigest(_ digest: SHA256.Digest) -> String {
    "sha256:" + digest.map { String(format: "%02x", $0) }.joined()
}

@main
struct RestoreImageProbe {
    static func main() async {
        do {
            try await writeRequirements()
        } catch ProbeError.digestMismatch {
            exit(2)
        } catch ProbeError.unsupported {
            exit(3)
        } catch {
            exit(1)
        }
    }

    private static func writeRequirements() async throws {
        let args = CommandLine.arguments
        guard args.count == 3, args[1].hasPrefix("/") else { throw ProbeError.input }
        guard #available(macOS 12, *), VZVirtualMachine.isSupported else {
            throw ProbeError.unsupported
        }

        let url = URL(fileURLWithPath: args[1])
        guard try url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
            throw ProbeError.input
        }
        let file = try FileHandle(forReadingFrom: url)
        defer { try? file.close() }
        var hash = SHA256()
        while let bytes = try file.read(upToCount: 1024 * 1024), !bytes.isEmpty {
            hash.update(data: bytes)
        }
        guard hexDigest(hash.finalize()) == args[2] else { throw ProbeError.digestMismatch }

        let image: VZMacOSRestoreImage = try await withCheckedThrowingContinuation { continuation in
            VZMacOSRestoreImage.load(from: url) { result in
                continuation.resume(with: result)
            }
        }
        guard let config = image.mostFeaturefulSupportedConfiguration else {
            throw ProbeError.unsupported
        }
        let limits = Requirements(
            build: image.buildVersion,
            hardware_model_digest: hexDigest(SHA256.hash(data: config.hardwareModel.dataRepresentation)),
            minimum_vcpu: max(
                config.minimumSupportedCPUCount,
                VZVirtualMachineConfiguration.minimumAllowedCPUCount
            ),
            minimum_ram_bytes: max(
                config.minimumSupportedMemorySize,
                VZVirtualMachineConfiguration.minimumAllowedMemorySize
            ),
            maximum_vcpu: VZVirtualMachineConfiguration.maximumAllowedCPUCount,
            maximum_ram_bytes: VZVirtualMachineConfiguration.maximumAllowedMemorySize
        )
        let output = try JSONEncoder().encode(limits)
        try FileHandle.standardOutput.write(contentsOf: output)
    }
}
#endif
