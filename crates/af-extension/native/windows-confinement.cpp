// Host-installed launcher. No package supplies or selects this executable.
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0A00
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <initguid.h>
#include <fwpmu.h>
#include <KnownFolders.h>
#include <sddl.h>
#include <shlobj.h>
#include <userenv.h>

#include <algorithm>
#include <array>
#include <cstdio>
#include <cwchar>
#include <cwctype>
#include <stdexcept>
#include <string>
#include <vector>

static void require(bool ok, const char* operation, unsigned long status = 0) {
    if (!ok) {
        std::fprintf(stderr, "%s failed (%lu)\n", operation, status ? status : GetLastError());
        throw std::runtime_error(operation);
    }
}

struct Handle {
    HANDLE value = nullptr;
    Handle() = default;
    explicit Handle(HANDLE handle) : value(handle) {}
    Handle(const Handle&) = delete;
    Handle& operator=(const Handle&) = delete;
    ~Handle() { close(); }
    void close() {
        if (value && value != INVALID_HANDLE_VALUE) CloseHandle(value);
        value = nullptr;
    }
};

struct EnvironmentBlock {
    std::wstring block;

    static std::wstring upper_name(const std::wstring& entry) {
        const size_t eq = entry.find(L'=');
        std::wstring name = eq == std::wstring::npos ? entry : entry.substr(0, eq);
        for (wchar_t& ch : name) ch = static_cast<wchar_t>(std::towupper(ch));
        return name;
    }

    static std::wstring known_folder(REFKNOWNFOLDERID id, const char* op) {
        wchar_t* raw = nullptr;
        require(SUCCEEDED(SHGetKnownFolderPath(id, 0, nullptr, &raw)) && raw != nullptr, op);
        std::wstring result(raw);
        CoTaskMemFree(raw);
        return result;
    }

    // Build an explicit minimal allowlisted environment from OS-known paths only.
    // Never call CreateEnvironmentBlock or inherit caller/registry user variables.
    void create_minimal(const std::wstring* temp_dir = nullptr) {
        std::wstring sysroot(MAX_PATH, L'\0');
        const UINT sysroot_len = GetSystemWindowsDirectoryW(sysroot.data(), static_cast<UINT>(sysroot.size()));
        require(sysroot_len > 2 && sysroot_len < sysroot.size(), "locate SystemRoot");
        sysroot.resize(sysroot_len);
        const std::wstring sysdrive = sysroot.substr(0, 2);
        const std::wstring profile = known_folder(FOLDERID_Profile, "locate UserProfile");
        const std::wstring local_app = known_folder(FOLDERID_LocalAppData, "locate LocalAppData");
        const std::wstring roaming_app = known_folder(FOLDERID_RoamingAppData, "locate AppData");
        const std::wstring temp = temp_dir ? *temp_dir : (local_app + L"\\Temp");

        std::vector<std::wstring> entries = {
            L"APPDATA=" + roaming_app,
            L"LOCALAPPDATA=" + local_app,
            L"SystemDrive=" + sysdrive,
            L"SystemRoot=" + sysroot,
            L"TEMP=" + temp,
            L"TMP=" + temp,
            L"USERPROFILE=" + profile,
            L"windir=" + sysroot,
        };
        std::sort(entries.begin(), entries.end(), [](const std::wstring& a, const std::wstring& b) {
            return upper_name(a) < upper_name(b);
        });
        block.clear();
        for (const auto& entry : entries) {
            block.append(entry);
            block.push_back(L'\0');
        }
        block.push_back(L'\0');
    }

    LPVOID data() { return block.data(); }
};

struct ConfinedChild {
    Handle process;
    Handle& job;
    ~ConfinedChild() {
        job.close();
        WaitForSingleObject(process.value, 5000);
    }
};

struct Profile {
    std::wstring name;
    PSID sid = nullptr;
    bool owned = false;

    bool remove() {
        if (sid) FreeSid(sid);
        if (!owned) return true;
        const HRESULT result = DeleteAppContainerProfile(name.c_str());
        if (FAILED(result)) std::fprintf(stderr, "delete AppContainer failed (%lu)\n",
                                         static_cast<unsigned long>(result));
        return SUCCEEDED(result);
    }
};

static bool missing(DWORD error) {
    return error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND;
}

struct Stage {
    std::wstring directory;
    std::wstring image;
    bool owned = false;

    bool remove() {
        if (!owned) return true;
        // A terminated child may leave the executable mapped briefly. Retry only
        // these two owned paths, and never recurse into a directory.
        for (int attempt = 0; attempt < 20; ++attempt) {
            const DWORD dir_attrs = GetFileAttributesW(directory.c_str());
            if (dir_attrs == INVALID_FILE_ATTRIBUTES && missing(GetLastError())) return true;
            if (dir_attrs == INVALID_FILE_ATTRIBUTES || (dir_attrs & FILE_ATTRIBUTE_REPARSE_POINT))
                break;
            const DWORD attrs = GetFileAttributesW(image.c_str());
            if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & (FILE_ATTRIBUTE_REPARSE_POINT
                                                              | FILE_ATTRIBUTE_DIRECTORY)))
                break;
            if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_READONLY))
                SetFileAttributesW(image.c_str(), FILE_ATTRIBUTE_NORMAL);
            if ((DeleteFileW(image.c_str()) || missing(GetLastError()))
                && (RemoveDirectoryW(directory.c_str()) || missing(GetLastError()))) return true;
            Sleep(50);
        }
        std::fprintf(stderr, "delete private staging image or directory failed\n");
        return false;
    }
};

static void require_launcher_alive(HANDLE launcher) {
    const DWORD result = WaitForSingleObject(launcher, 0);
    if (result == WAIT_OBJECT_0) throw std::runtime_error("launcher exited");
    require(result == WAIT_TIMEOUT, "check launcher lifetime");
}

static void checkpoint(HANDLE owner, const std::wstring& probe, const wchar_t* phase,
                       const Profile& profile) {
    const bool pause = probe == phase;
    if (pause || (probe == L"normal" && std::wstring(phase) == L"running")) {
        std::fprintf(stderr, "cleanup-probe %ls %ls\n", probe.c_str(), profile.name.c_str());
        std::fflush(stderr);
    }
    if (pause) {
        require(WaitForSingleObject(owner, 10000) == WAIT_OBJECT_0, "wait for forced launcher exit");
    }
    require_launcher_alive(owner);
}

struct Wfp {
    HANDLE engine = nullptr;
    ~Wfp() { if (engine) FwpmEngineClose0(engine); }

    void block(PSID sid, GUID key) {
        FWPM_SESSION0 session{};
        session.flags = FWPM_SESSION_FLAG_DYNAMIC;
        session.txnWaitTimeoutInMSec = 2000;
        check(FwpmEngineOpen0(nullptr, RPC_C_AUTHN_WINNT, nullptr, &session, &engine),
              "FwpmEngineOpen");
        check(FwpmTransactionBegin0(engine, 0), "FwpmTransactionBegin");
        FWPM_SUBLAYER0 sublayer{};
        sublayer.subLayerKey = key;
        sublayer.displayData.name = const_cast<wchar_t*>(L"Afactory no network");
        sublayer.weight = 0xffff;
        check(FwpmSubLayerAdd0(engine, &sublayer, nullptr), "FwpmSubLayerAdd");
        FWPM_FILTER_CONDITION0 condition{};
        condition.fieldKey = FWPM_CONDITION_ALE_PACKAGE_ID;
        condition.matchType = FWP_MATCH_EQUAL;
        condition.conditionValue.type = FWP_SID;
        condition.conditionValue.sid = static_cast<SID*>(sid);
        const GUID layers[] = {
            FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_CONNECT_V6,
            FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4, FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
            FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V4, FWPM_LAYER_ALE_RESOURCE_ASSIGNMENT_V6,
        };
        for (const auto& layer : layers) {
            FWPM_FILTER0 filter{};
            filter.displayData.name = sublayer.displayData.name;
            filter.layerKey = layer;
            filter.subLayerKey = key;
            filter.weight.type = FWP_UINT8;
            filter.weight.uint8 = 15;
            filter.flags = FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT;
            filter.numFilterConditions = 1;
            filter.filterCondition = &condition;
            filter.action.type = FWP_ACTION_BLOCK;
            check(FwpmFilterAdd0(engine, &filter, nullptr, nullptr), "FwpmFilterAdd");
        }
        check(FwpmTransactionCommit0(engine), "FwpmTransactionCommit");
    }

    static void check(DWORD result, const char* operation) {
        require(result == ERROR_SUCCESS, operation, result);
    }
};

struct Attributes {
    std::vector<unsigned char> bytes;
    LPPROC_THREAD_ATTRIBUTE_LIST list = nullptr;

    explicit Attributes(DWORD count) {
        SIZE_T size = 0;
        InitializeProcThreadAttributeList(nullptr, count, 0, &size);
        require(size != 0, "size process attributes");
        bytes.resize(size);
        auto* storage = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(bytes.data());
        require(InitializeProcThreadAttributeList(storage, count, 0, &size) != 0,
                "initialize process attributes");
        list = storage;
    }

    ~Attributes() { if (list) DeleteProcThreadAttributeList(list); }

    void add(DWORD_PTR key, void* value, SIZE_T size) {
        require(UpdateProcThreadAttribute(list, 0, key, value, size, nullptr, nullptr) != 0,
                "set process attribute");
    }
};

static std::wstring guid_text(GUID id) {
    wchar_t text[40]{};
    require(StringFromGUID2(id, text, 40) != 0, "format GUID");
    std::wstring result(text);
    return result.substr(1, result.size() - 2);
}

static DWORD CALLBACK copy_progress(LARGE_INTEGER, LARGE_INTEGER, LARGE_INTEGER, LARGE_INTEGER,
                                    DWORD, DWORD, HANDLE, HANDLE, LPVOID owner) {
    return WaitForSingleObject(owner, 0) == WAIT_TIMEOUT ? PROGRESS_CONTINUE : PROGRESS_CANCEL;
}

static void stage_image(Stage& stage, const wchar_t* source, const Profile& profile,
                        HANDLE owner, const std::wstring& probe) {
    wchar_t* local = nullptr;
    require(SUCCEEDED(SHGetKnownFolderPath(FOLDERID_LocalAppData, 0, nullptr, &local)),
            "find local application data");
    stage.directory = std::wstring(local) + L"\\" + profile.name;
    CoTaskMemFree(local);
    stage.image = stage.directory + L"\\worker.exe";

    wchar_t* sid_text = nullptr;
    require(ConvertSidToStringSidW(profile.sid, &sid_text) != 0, "format package SID");
    // The low-integrity package gets read and execute. Only the owning host can update the image.
    const std::wstring dacl = std::wstring(L"D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
                              + L"(A;OICI;FA;;;OW)(A;OICI;GRGX;;;" + sid_text + L")";
    const std::wstring package_sid(sid_text);
    LocalFree(sid_text);
    PSECURITY_DESCRIPTOR descriptor = nullptr;
    require(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                dacl.c_str(), SDDL_REVISION_1, &descriptor, nullptr) != 0, "build staging ACL");
    SECURITY_ATTRIBUTES security{sizeof(security), descriptor, FALSE};
    const BOOL created = CreateDirectoryW(stage.directory.c_str(), &security);
    const DWORD error = GetLastError();
    LocalFree(descriptor);
    require(created != 0, "create private staging directory", error);
    stage.owned = true;
    checkpoint(owner, probe, L"directory", profile);
    require(CopyFileExW(source, stage.image.c_str(), copy_progress, owner, nullptr,
                        COPY_FILE_FAIL_IF_EXISTS) != 0, "stage worker image");
    checkpoint(owner, probe, L"image", profile);
    const std::wstring image_dacl = std::wstring(L"D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(A;;GRGX;;;")
                                    + package_sid + L")";
    descriptor = nullptr;
    require(ConvertStringSecurityDescriptorToSecurityDescriptorW(image_dacl.c_str(),
                SDDL_REVISION_1, &descriptor, nullptr) != 0, "build image ACL");
    const BOOL restricted = SetFileSecurityW(stage.image.c_str(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, descriptor);
    const DWORD acl_error = GetLastError();
    LocalFree(descriptor);
    require(restricted != 0, "set read-only image ACL", acl_error);
}

static void read_only_mapping(const wchar_t* path, Handle& section) {
    SECURITY_ATTRIBUTES inherit{sizeof(inherit), nullptr, TRUE};
    Handle file(CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING,
                           FILE_FLAG_OPEN_REPARSE_POINT, nullptr));
    BY_HANDLE_FILE_INFORMATION info{};
    LARGE_INTEGER size{};
    require(file.value != INVALID_HANDLE_VALUE && GetFileType(file.value) == FILE_TYPE_DISK
                && GetFileInformationByHandle(file.value, &info)
                && !(info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)
                && GetFileSizeEx(file.value, &size) && size.QuadPart > 0
                && size.QuadPart <= 64LL * 1024 * 1024,
            "open bounded mapping source");
    Handle full(CreateFileMappingW(file.value, nullptr, PAGE_READONLY, 0, 0, nullptr));
    require(full.value != nullptr && DuplicateHandle(GetCurrentProcess(), full.value,
                GetCurrentProcess(), &section.value, FILE_MAP_READ, inherit.bInheritHandle, 0),
            "create read-only inherited mapping");
}

static int child_probe(wchar_t** argv) {
    const auto mapping = reinterpret_cast<HANDLE>(std::stoull(argv[2]));
    const auto ready = reinterpret_cast<HANDLE>(std::stoull(argv[3]));
    auto* bytes = static_cast<const char*>(MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 2));
    require(bytes && bytes[0] == 'M' && bytes[1] == 'Z', "read mapped executable signature");
    UnmapViewOfFile(bytes);
    require(MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 2) == nullptr
                && GetLastError() == ERROR_ACCESS_DENIED, "deny writable view");

    WSADATA winsock{};
    require(WSAStartup(MAKEWORD(2, 2), &winsock) == 0, "initialize Winsock");
    for (int family : {AF_INET, AF_INET6}) {
        const SOCKET sock = socket(family, SOCK_RAW, family == AF_INET ? IPPROTO_ICMP : IPPROTO_ICMPV6);
        int wsa_error = sock == INVALID_SOCKET ? WSAGetLastError() : 0;
        int bind_rc = -2;
        int send_rc = -2;
        if (sock != INVALID_SOCKET) {
            if (family == AF_INET) {
                sockaddr_in local{};
                local.sin_family = AF_INET;
                local.sin_addr.s_addr = htonl(INADDR_ANY);
                bind_rc = bind(sock, reinterpret_cast<const sockaddr*>(&local), sizeof(local));
                if (bind_rc == SOCKET_ERROR) {
                    wsa_error = WSAGetLastError();
                } else {
                    sockaddr_in dst{};
                    dst.sin_family = AF_INET;
                    dst.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                    const char payload[8]{8, 0, 0, 0, 0, 0, 0, 0};
                    send_rc = sendto(sock, payload, sizeof(payload), 0,
                                     reinterpret_cast<const sockaddr*>(&dst), sizeof(dst));
                    if (send_rc == SOCKET_ERROR) wsa_error = WSAGetLastError();
                }
            } else {
                sockaddr_in6 local{};
                local.sin6_family = AF_INET6;
                local.sin6_addr = in6addr_any;
                bind_rc = bind(sock, reinterpret_cast<const sockaddr*>(&local), sizeof(local));
                if (bind_rc == SOCKET_ERROR) {
                    wsa_error = WSAGetLastError();
                } else {
                    sockaddr_in6 dst{};
                    dst.sin6_family = AF_INET6;
                    dst.sin6_addr = in6addr_loopback;
                    const char payload[8]{128, 0, 0, 0, 0, 0, 0, 0};
                    send_rc = sendto(sock, payload, sizeof(payload), 0,
                                     reinterpret_cast<const sockaddr*>(&dst), sizeof(dst));
                    if (send_rc == SOCKET_ERROR) wsa_error = WSAGetLastError();
                }
            }
            closesocket(sock);
        }
        if (wsa_error != WSAEACCES) {
            std::fprintf(stderr, "raw-socket-diag family=%d sock_ok=%d bind_rc=%d send_rc=%d wsa=%d\n",
                         family, sock != INVALID_SOCKET ? 1 : 0, bind_rc, send_rc, wsa_error);
        }
        require(wsa_error == WSAEACCES, "deny raw socket", static_cast<unsigned long>(wsa_error));
    }
    WSACleanup();
    require(SetEvent(ready) != 0, "signal confined probe completion");
    Sleep(INFINITE);
    return 1;
}

static DWORD launch(int argc, wchar_t** argv, HANDLE owner, Profile& profile, Stage& stage) {
    require(argc == 4 || argc == 5 || argc == 6, "validate launcher arguments");
    const auto memory = std::stoull(argv[1]);
    require(memory != 0 && memory <= SIZE_MAX, "validate job memory");
    const std::wstring mode = argc >= 5 ? argv[4] : L"";
    const bool cleanup_probe = argc == 6 && mode == L"--cleanup-probe";
    const std::wstring phase = cleanup_probe ? argv[5] : L"";
    require(!cleanup_probe || phase == L"profile" || phase == L"directory"
                || phase == L"image" || phase == L"running" || phase == L"normal",
            "validate cleanup probe phase");
    const bool native_probe = (argc == 5 && mode == L"--native-probe") || cleanup_probe;
    const bool tcp_probe = argc == 6 && mode == L"--probe";
    require(argc == 4 || native_probe || tcp_probe, "validate worker mode");
    if (tcp_probe) {
        const std::wstring port = argv[5];
        require(!port.empty() && port.find_first_not_of(L"0123456789") == std::wstring::npos
                && std::stoul(port) > 0 && std::stoul(port) <= 65535, "validate probe port");
    }

    GUID id{};
    require(SUCCEEDED(CoCreateGuid(&id)), "allocate unique confinement identity");
    require_launcher_alive(owner);
    profile.name = L"af.worker." + guid_text(id);
    require(SUCCEEDED(CreateAppContainerProfile(profile.name.c_str(), L"Afactory confined worker",
                L"Offline AFL extension", nullptr, 0, &profile.sid)), "create AppContainer");

    profile.owned = true;
    checkpoint(owner, phase, L"profile", profile);

    std::wstring self(32768, L'\0');
    if (native_probe) {
        const DWORD length = GetModuleFileNameW(nullptr, self.data(), static_cast<DWORD>(self.size()));
        require(length > 0 && length < self.size(), "locate native probe image");
    }
    stage_image(stage, native_probe ? self.c_str() : argv[3], profile, owner, phase);
    require_launcher_alive(owner);

    Wfp wfp;
    wfp.block(profile.sid, id);

    Handle job(CreateJobObjectW(nullptr, nullptr));
    require(job.value != nullptr, "create JobObject");
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits{};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_MEMORY;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.JobMemoryLimit = static_cast<SIZE_T>(memory);
    require(SetInformationJobObject(job.value, JobObjectExtendedLimitInformation,
                &limits, sizeof(limits)) != 0, "set JobObject limits");

    SECURITY_CAPABILITIES capabilities{};
    capabilities.AppContainerSid = profile.sid;
    std::array<Handle, 3> stdio;
    std::vector<HANDLE> inherited;
    const DWORD standard[] = {STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE};
    for (size_t i = 0; i != stdio.size(); ++i) {
        const HANDLE handle = GetStdHandle(standard[i]);
        require(GetFileType(handle) == FILE_TYPE_PIPE && DuplicateHandle(GetCurrentProcess(),
                    handle, GetCurrentProcess(), &stdio[i].value, 0, TRUE, DUPLICATE_SAME_ACCESS),
                "isolate standard pipe");
        inherited.push_back(stdio[i].value);
    }

    std::wstring command = L"\"" + stage.image + L"\"";
    if (tcp_probe) command += std::wstring(L" --probe ") + argv[5];
    Handle mapping;
    Handle ready;
    if (native_probe || *argv[2]) {
        read_only_mapping(native_probe ? argv[3] : argv[2], mapping);
        inherited.push_back(mapping.value);
        // Reference RPC is non-SHM. A launcher caller requesting a mapping receives an
        // opaque handle via the private worker argument for its own mapping protocol.
        command += native_probe ? L" --child-probe " : L" --win-ro-mapping ";
        command += std::to_wstring(reinterpret_cast<UINT_PTR>(mapping.value));
    }
    if (native_probe) {
        SECURITY_ATTRIBUTES inherit{sizeof(inherit), nullptr, TRUE};
        ready.value = CreateEventW(&inherit, TRUE, FALSE, nullptr);
        require(ready.value != nullptr, "create native probe event");
        inherited.push_back(ready.value);
        command += L" " + std::to_wstring(reinterpret_cast<UINT_PTR>(ready.value));
    }

    Attributes attributes(3);
    attributes.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities, sizeof(capabilities));
    attributes.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &job.value, sizeof(job.value));
    attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited.data(),
                   inherited.size() * sizeof(HANDLE));
    STARTUPINFOEXW startup{};
    startup.StartupInfo.cb = sizeof(startup);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdio[0].value;
    startup.StartupInfo.hStdOutput = stdio[1].value;
    startup.StartupInfo.hStdError = stdio[2].value;
    startup.lpAttributeList = attributes.list;
    PROCESS_INFORMATION process{};
    EnvironmentBlock environment;
    environment.create_minimal(&stage.directory);
    Handle base_token;
    require(OpenProcessToken(GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY, &base_token.value) != 0,
            "open process token for AppContainer");
    BYTE admin_sid[SECURITY_MAX_SID_SIZE]{};
    DWORD admin_sid_size = sizeof(admin_sid);
    require(CreateWellKnownSid(WinBuiltinAdministratorsSid, nullptr, admin_sid, &admin_sid_size) != 0,
            "build Administrators SID");
    SID_AND_ATTRIBUTES disable_sids[] = {{admin_sid, 0}};
    Handle restricted_token;
    require(CreateRestrictedToken(base_token.value, DISABLE_MAX_PRIVILEGE,
                1, disable_sids, 0, nullptr, 0, nullptr, &restricted_token.value) != 0,
            "create restricted token for AppContainer");
    require_launcher_alive(owner);
    require(CreateProcessAsUserW(restricted_token.value, stage.image.c_str(), command.data(),
                nullptr, nullptr, TRUE,
                CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT, environment.data(), stage.directory.c_str(),
                &startup.StartupInfo, &process) != 0, "start suspended AppContainer");
    ConfinedChild child{Handle(process.hProcess), job};
    Handle thread(process.hThread);
    Handle token;
    BOOL in_job = FALSE;
    DWORD appcontainer = 0, length = 0;
    alignas(TOKEN_APPCONTAINER_INFORMATION)
        BYTE identity[sizeof(TOKEN_APPCONTAINER_INFORMATION) + SECURITY_MAX_SID_SIZE]{};
    const auto* assigned = reinterpret_cast<const TOKEN_APPCONTAINER_INFORMATION*>(identity);
    require(IsProcessInJob(child.process.value, job.value, &in_job) && in_job
                && OpenProcessToken(child.process.value, TOKEN_QUERY, &token.value)
                && GetTokenInformation(token.value, TokenIsAppContainer, &appcontainer,
                                       sizeof(appcontainer), &length)
                && appcontainer
                && GetTokenInformation(token.value, TokenAppContainerSid, identity,
                                       sizeof(identity), &length)
                && assigned->TokenAppContainer && EqualSid(assigned->TokenAppContainer, profile.sid),
            "verify process confinement before resume");
    require_launcher_alive(owner);
    require(ResumeThread(thread.value) == 1, "resume confined worker");
    if (native_probe) {
        const HANDLE events[] = {owner, ready.value, child.process.value};
        require(WaitForMultipleObjects(3, events, FALSE, 5000) == WAIT_OBJECT_0 + 1,
                "complete AppContainer raw socket and read-only mapping probes");
        checkpoint(owner, phase, L"running", profile);
        job.close();
        require(WaitForSingleObject(child.process.value, 5000) == WAIT_OBJECT_0,
                "kill worker on JobObject close");
        constexpr char proof[] = R"({"raw_socket_denied":true,"read_only_mapping":true,"job_kill":true})";
        constexpr DWORD proof_length = sizeof(proof) - 1;
        static_assert(proof_length < 256);
        const unsigned char header[] = {0, 0, 0, static_cast<unsigned char>(proof_length)};
        DWORD written = 0;
        require(WriteFile(stdio[1].value, header, sizeof(header), &written, nullptr)
                    && written == sizeof(header)
                    && WriteFile(stdio[1].value, proof, proof_length, &written, nullptr)
                    && written == proof_length, "report Windows native probe");
        return 0;
    }

    const HANDLE events[] = {owner, child.process.value};
    require(WaitForMultipleObjects(2, events, FALSE, 15000) == WAIT_OBJECT_0 + 1,
            "wait for confined worker");
    DWORD status = 1;
    require(GetExitCodeProcess(child.process.value, &status) != 0, "get confined worker exit");
    return status;
}

// Preserve the exact original arguments across CreateProcessW, including spaces,
// embedded quotes, and trailing backslashes.
static std::wstring quote(const wchar_t* argument) {
    std::wstring result = L"\"";
    size_t slashes = 0;
    for (const wchar_t* c = argument; *c; ++c) {
        if (*c == L'\\') {
            ++slashes;
            continue;
        }
        result.append(*c == L'"' ? 2 * slashes + 1 : slashes, L'\\');
        result += *c;
        slashes = 0;
    }
    result.append(2 * slashes, L'\\');
    return result + L'"';
}

static DWORD supervise(int argc, wchar_t** argv) {
    // af-process can forcibly terminate this process. The resource owner waits
    // on a real, inherited process handle, so it still unwinds on that path.
    // Only the resource owner holds the JobObject; the AppContainer inherits
    // neither the launcher handle nor any handle with rights to the job.
    Handle owner;
    const HANDLE current = GetCurrentProcess();
    require(DuplicateHandle(current, current, current, &owner.value, SYNCHRONIZE, TRUE, 0),
            "duplicate launcher lifetime handle");
    std::array<Handle, 3> stdio;
    std::array<HANDLE, 4> inherited{owner.value};
    const DWORD standard[] = {STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE};
    for (size_t i = 0; i != stdio.size(); ++i) {
        const HANDLE handle = GetStdHandle(standard[i]);
        require(GetFileType(handle) == FILE_TYPE_PIPE && DuplicateHandle(current, handle, current,
                    &stdio[i].value, 0, TRUE, DUPLICATE_SAME_ACCESS), "isolate launcher pipe");
        inherited[i + 1] = stdio[i].value;
    }

    std::wstring self(32768, L'\0');
    const DWORD length = GetModuleFileNameW(nullptr, self.data(), static_cast<DWORD>(self.size()));
    require(length > 0 && length < self.size(), "locate confinement launcher");
    self.resize(length);
    std::wstring command = quote(self.c_str()) + L" --owned-launch "
        + std::to_wstring(reinterpret_cast<UINT_PTR>(owner.value));
    for (int i = 1; i < argc; ++i) command += L" " + quote(argv[i]);

    Attributes attributes(1);
    attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited.data(),
                   inherited.size() * sizeof(HANDLE));
    STARTUPINFOEXW startup{};
    startup.StartupInfo.cb = sizeof(startup);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdio[0].value;
    startup.StartupInfo.hStdOutput = stdio[1].value;
    startup.StartupInfo.hStdError = stdio[2].value;
    startup.lpAttributeList = attributes.list;
    PROCESS_INFORMATION process{};
    EnvironmentBlock environment;
    environment.create_minimal();
    require(CreateProcessW(self.c_str(), command.data(), nullptr, nullptr, TRUE,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.data(), nullptr, &startup.StartupInfo, &process) != 0,
            "start confinement resource owner");
    Handle child(process.hProcess);
    Handle thread(process.hThread);
    require(WaitForSingleObject(child.value, INFINITE) == WAIT_OBJECT_0, "wait for resource owner");
    DWORD status = 125;
    require(GetExitCodeProcess(child.value, &status) != 0, "get resource owner exit");
    return status;
}

static DWORD run_owned(int argc, wchar_t** argv, HANDLE owner) {
    Handle lifetime(owner);
    Profile profile;
    Stage stage;
    DWORD status = 125;
    try {
        status = launch(argc, argv, lifetime.value, profile, stage);
    } catch (const std::exception&) {
        // The child and JobObject have unwound before removing the image and profile.
    }
    const bool image_removed = stage.remove();
    const bool profile_removed = profile.remove();
    return image_removed && profile_removed ? status : 125;
}

int wmain(int argc, wchar_t** argv) {
    try {
        if (argc == 4 && std::wstring(argv[1]) == L"--child-probe") {
            return child_probe(argv);
        }
        if (argc >= 3 && std::wstring(argv[1]) == L"--owned-launch") {
            const auto owner = reinterpret_cast<HANDLE>(std::stoull(argv[2]));
            return static_cast<int>(run_owned(argc - 2, argv + 2, owner));
        }
        return static_cast<int>(supervise(argc, argv));
    } catch (const std::exception&) {
        return 125;
    }
}
