// Swift copy of the socket API shapes in libs/core/src/api.rs, job.rs and
// run.rs. Every file in api/examples must decode here and in Rust.
//
// Keys are written out in CodingKeys, not converted by a key strategy: a
// strategy would also change the keys of `env` ("REVIEW_LIMIT").
// Times stay strings, as the daemon sends them; `ApiDate` reads them.

import Foundation

public let apiVersion = "1.8"

public func apiMajor(_ version: String) -> Int? {
    version.split(separator: ".").first.flatMap { Int($0) }
}

public enum Api {
    public static let decoder = JSONDecoder()

    public static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys]
        return e
    }()
}

/// RFC 3339 times from the daemon: `2026-10-28T11:02:55Z` or
/// `2026-10-28T12:02:55+01:00`, with or without fractions of a second.
public enum ApiDate {
    nonisolated(unsafe) private static let plain: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()

    nonisolated(unsafe) private static let fractional: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()

    private static let lock = NSLock()

    /// Parsed times, kept: the views parse the same run times again and
    /// again, and ISO8601DateFormatter is slow. Emptied when it grows large.
    nonisolated(unsafe) private static var parsed: [String: Date] = [:]

    public static func parse(_ text: String?) -> Date? {
        guard let text else { return nil }
        lock.lock()
        defer { lock.unlock() }
        if let date = parsed[text] { return date }
        guard let date = plain.date(from: text) ?? fractional.date(from: text) else { return nil }
        if parsed.count >= 50_000 { parsed.removeAll(keepingCapacity: true) }
        parsed[text] = date
        return date
    }
}

// MARK: - Envelope

public struct ApiError: Codable, Error, Equatable, Sendable, LocalizedError {
    public var code: String
    public var message: String
    public var errorDescription: String? { message }

    public init(code: String, message: String) {
        self.code = code
        self.message = message
    }
}

public struct Empty: Codable, Equatable, Sendable {
    public init() {}
}

public struct HelloParams: Codable, Equatable, Sendable {
    public var client: String
    public var apiVersion: String

    public init(client: String, apiVersion: String) {
        self.client = client
        self.apiVersion = apiVersion
    }

    enum CodingKeys: String, CodingKey {
        case client
        case apiVersion = "api_version"
    }
}

public struct HelloResult: Codable, Equatable, Sendable {
    public var daemonVersion: String
    public var apiVersion: String

    enum CodingKeys: String, CodingKey {
        case daemonVersion = "daemon_version"
        case apiVersion = "api_version"
    }
}

// MARK: - Jobs

public enum JobKind: String, Codable, CaseIterable, Sendable, Identifiable {
    case shell, claude, codex

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .shell: "Shell"
        case .claude: "Claude"
        case .codex: "Codex"
        }
    }
}

/// Which ends start a monitor (`@always`) again (libs/core/src/monitor.rs).
public enum RestartOn: String, Codable, CaseIterable, Sendable, Identifiable {
    /// Every end: a failure and a success.
    case always
    /// An exit code other than 0, a signal, or a reported error.
    case failure
    /// Exit code 0 only.
    case success

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .always: "Every end"
        case .failure: "Failure only"
        case .success: "Success only"
        }
    }
}

/// When a monitor starts again after its run ended. Defaults are left out
/// of the JSON, as on the Rust side.
public struct Restart: Codable, Equatable, Sendable {
    public static let defaultDelay: UInt64 = 5

    public var on: RestartOn
    /// The most restarts in a row; nil: no limit.
    public var max: UInt32?
    /// The wait before the first restart in a row; it doubles with each one
    /// more, up to 5 minutes.
    public var delaySecs: UInt64
    /// Exit codes that never start it again.
    public var stopCodes: [Int32]

    public init(on: RestartOn = .always, max: UInt32? = nil, delaySecs: UInt64 = Restart.defaultDelay, stopCodes: [Int32] = []) {
        self.on = on
        self.max = max
        self.delaySecs = delaySecs
        self.stopCodes = stopCodes
    }

    enum CodingKeys: String, CodingKey {
        case on, max
        case delaySecs = "delay_secs"
        case stopCodes = "stop_codes"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        on = try c.decodeIfPresent(RestartOn.self, forKey: .on) ?? .always
        max = try c.decodeIfPresent(UInt32.self, forKey: .max)
        delaySecs = try c.decodeIfPresent(UInt64.self, forKey: .delaySecs) ?? Self.defaultDelay
        stopCodes = try c.decodeIfPresent([Int32].self, forKey: .stopCodes) ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        if on != .always { try c.encode(on, forKey: .on) }
        try c.encodeIfPresent(max, forKey: .max)
        if delaySecs != Self.defaultDelay { try c.encode(delaySecs, forKey: .delaySecs) }
        if !stopCodes.isEmpty { try c.encode(stopCodes, forKey: .stopCodes) }
    }
}

public struct Job: Codable, Equatable, Sendable, Identifiable {
    public static let defaultTimeout: UInt64 = 3600
    public static let always = "@always"
    public static let random = "@random"

    /// The schedule has random times (`@random 4/day gap 3h`): the daemon
    /// chooses the next one when a run ends, so it has no list of times.
    public static func isRandom(_ schedule: String) -> Bool {
        schedule.trimmingCharacters(in: .whitespaces).lowercased().hasPrefix(random)
    }

    /// a-z, 0-9 and '-': `weekly-deps-check`.
    public var id: String
    /// A cron expression, `@at YYYY-MM-DD HH:MM[:SS]` in local time, or
    /// `@always` for a monitor. The daemon saves `@in 20m` as `@at`.
    public var schedule: String
    public var kind: JobKind
    public var command: String?
    public var prompt: String?
    public var model: String?
    public var permissionMode: String?
    public var args: [String]
    public var dir: String
    public var env: [String: String]
    /// Variable name to secret name. The daemon reads the value from the
    /// Keychain when the run starts.
    public var secretEnv: [String: String]
    public var timeoutSecs: UInt64
    public var enabled: Bool
    public var catchUp: Bool
    /// `@always` only: when its run starts again. Nil: after every end.
    public var restart: Restart?
    public var note: String
    /// An SVG drawing, cleaned by the daemon. Nil: the default icon of the
    /// kind. When saving, nil keeps the old icon and "" removes it.
    public var icon: String?
    /// Draw the icon in its own colors; otherwise its shape in the text color.
    public var iconColors: Bool
    /// Set by the daemon.
    public var updatedAt: String?

    public init(id: String, schedule: String, kind: JobKind, command: String? = nil, prompt: String? = nil,
                model: String? = nil, permissionMode: String? = nil, args: [String] = [], dir: String,
                env: [String: String] = [:], secretEnv: [String: String] = [:], timeoutSecs: UInt64 = Job.defaultTimeout,
                enabled: Bool = true, catchUp: Bool = true, restart: Restart? = nil, note: String = "", icon: String? = nil,
                iconColors: Bool = false, updatedAt: String? = nil) {
        self.id = id
        self.schedule = schedule
        self.kind = kind
        self.command = command
        self.prompt = prompt
        self.model = model
        self.permissionMode = permissionMode
        self.args = args
        self.dir = dir
        self.env = env
        self.secretEnv = secretEnv
        self.timeoutSecs = timeoutSecs
        self.enabled = enabled
        self.catchUp = catchUp
        self.restart = restart
        self.note = note
        self.icon = icon
        self.iconColors = iconColors
        self.updatedAt = updatedAt
    }

    enum CodingKeys: String, CodingKey {
        case id, schedule, kind, command, prompt, model, args, dir, env, enabled, note, icon, restart
        case iconColors = "icon_colors"
        case permissionMode = "permission_mode"
        case secretEnv = "secret_env"
        case timeoutSecs = "timeout_secs"
        case catchUp = "catch_up"
        case updatedAt = "updated_at"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        schedule = try c.decode(String.self, forKey: .schedule)
        kind = try c.decode(JobKind.self, forKey: .kind)
        command = try c.decodeIfPresent(String.self, forKey: .command)
        prompt = try c.decodeIfPresent(String.self, forKey: .prompt)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        permissionMode = try c.decodeIfPresent(String.self, forKey: .permissionMode)
        args = try c.decodeIfPresent([String].self, forKey: .args) ?? []
        dir = try c.decode(String.self, forKey: .dir)
        env = try c.decodeIfPresent([String: String].self, forKey: .env) ?? [:]
        secretEnv = try c.decodeIfPresent([String: String].self, forKey: .secretEnv) ?? [:]
        timeoutSecs = try c.decodeIfPresent(UInt64.self, forKey: .timeoutSecs) ?? Self.defaultTimeout
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
        catchUp = try c.decodeIfPresent(Bool.self, forKey: .catchUp) ?? true
        restart = try c.decodeIfPresent(Restart.self, forKey: .restart)
        note = try c.decodeIfPresent(String.self, forKey: .note) ?? ""
        icon = try c.decodeIfPresent(String.self, forKey: .icon)
        iconColors = try c.decodeIfPresent(Bool.self, forKey: .iconColors) ?? false
        updatedAt = try c.decodeIfPresent(String.self, forKey: .updatedAt)
    }

    // Same omissions as the Rust side, so a round trip gives the same JSON.
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(schedule, forKey: .schedule)
        try c.encode(kind, forKey: .kind)
        try c.encodeIfPresent(command, forKey: .command)
        try c.encodeIfPresent(prompt, forKey: .prompt)
        try c.encodeIfPresent(model, forKey: .model)
        try c.encodeIfPresent(permissionMode, forKey: .permissionMode)
        if !args.isEmpty { try c.encode(args, forKey: .args) }
        try c.encode(dir, forKey: .dir)
        if !env.isEmpty { try c.encode(env, forKey: .env) }
        if !secretEnv.isEmpty { try c.encode(secretEnv, forKey: .secretEnv) }
        try c.encode(timeoutSecs, forKey: .timeoutSecs)
        try c.encode(enabled, forKey: .enabled)
        try c.encode(catchUp, forKey: .catchUp)
        try c.encodeIfPresent(restart, forKey: .restart)
        if !note.isEmpty { try c.encode(note, forKey: .note) }
        try c.encodeIfPresent(icon, forKey: .icon)
        if iconColors { try c.encode(iconColors, forKey: .iconColors) }
        try c.encodeIfPresent(updatedAt, forKey: .updatedAt)
    }

    /// A monitor: the schedule `@always`.
    public var isMonitor: Bool { schedule.trimmingCharacters(in: .whitespaces).lowercased() == Self.always }

    /// Random times: the schedule `@random …`.
    public var isRandom: Bool { Self.isRandom(schedule) }
}

/// What a monitor is doing now.
public enum MonitorState: String, Codable, Sendable {
    /// Its run runs.
    case running
    /// Its run ended; it starts again at the job's `nextRun`.
    case waiting
    /// It does not start again by itself; `message` says why.
    case stopped
    /// The job is off.
    case off
}

public struct MonitorView: Codable, Equatable, Sendable {
    public var state: MonitorState
    /// Restarts in a row since the last run that stayed up a minute.
    public var restarts: UInt32
    public var message: String

    public init(state: MonitorState, restarts: UInt32 = 0, message: String = "") {
        self.state = state
        self.restarts = restarts
        self.message = message
    }

    enum CodingKeys: String, CodingKey {
        case state, restarts, message
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        state = try c.decode(MonitorState.self, forKey: .state)
        restarts = try c.decodeIfPresent(UInt32.self, forKey: .restarts) ?? 0
        message = try c.decodeIfPresent(String.self, forKey: .message) ?? ""
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(state, forKey: .state)
        try c.encode(restarts, forKey: .restarts)
        if !message.isEmpty { try c.encode(message, forKey: .message) }
    }
}

/// What the user allowed when they let a job read its secrets: the fields
/// that decide what the run does with them. A change to any needs a new OK.
public struct SecretScope: Codable, Equatable, Sendable {
    public var kind: JobKind
    public var command: String?
    public var prompt: String?
    public var model: String?
    public var permissionMode: String?
    public var args: [String]
    public var dir: String
    public var env: [String: String]
    public var secretEnv: [String: String]

    public init(kind: JobKind, command: String? = nil, prompt: String? = nil, model: String? = nil,
                permissionMode: String? = nil, args: [String] = [], dir: String,
                env: [String: String] = [:], secretEnv: [String: String] = [:]) {
        self.kind = kind
        self.command = command
        self.prompt = prompt
        self.model = model
        self.permissionMode = permissionMode
        self.args = args
        self.dir = dir
        self.env = env
        self.secretEnv = secretEnv
    }

    public init(_ job: Job) {
        self.init(kind: job.kind, command: job.command, prompt: job.prompt, model: job.model,
                  permissionMode: job.permissionMode, args: job.args, dir: job.dir, env: job.env, secretEnv: job.secretEnv)
    }

    enum CodingKeys: String, CodingKey {
        case kind, command, prompt, model, args, dir, env
        case permissionMode = "permission_mode"
        case secretEnv = "secret_env"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(JobKind.self, forKey: .kind)
        command = try c.decodeIfPresent(String.self, forKey: .command)
        prompt = try c.decodeIfPresent(String.self, forKey: .prompt)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        permissionMode = try c.decodeIfPresent(String.self, forKey: .permissionMode)
        args = try c.decodeIfPresent([String].self, forKey: .args) ?? []
        dir = try c.decode(String.self, forKey: .dir)
        env = try c.decodeIfPresent([String: String].self, forKey: .env) ?? [:]
        secretEnv = try c.decodeIfPresent([String: String].self, forKey: .secretEnv) ?? [:]
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(kind, forKey: .kind)
        try c.encodeIfPresent(command, forKey: .command)
        try c.encodeIfPresent(prompt, forKey: .prompt)
        try c.encodeIfPresent(model, forKey: .model)
        try c.encodeIfPresent(permissionMode, forKey: .permissionMode)
        if !args.isEmpty { try c.encode(args, forKey: .args) }
        try c.encode(dir, forKey: .dir)
        if !env.isEmpty { try c.encode(env, forKey: .env) }
        if !secretEnv.isEmpty { try c.encode(secretEnv, forKey: .secretEnv) }
    }
}

/// What the user allowed the last time, for a job that changed since.
public struct PastApproval: Codable, Equatable, Sendable {
    public var allowedAt: String
    public var job: SecretScope

    public init(allowedAt: String, job: SecretScope) {
        self.allowedAt = allowedAt
        self.job = job
    }

    enum CodingKeys: String, CodingKey {
        case job
        case allowedAt = "allowed_at"
    }
}

/// A job with what the daemon knows about it. The job's fields are
/// flattened into the same object.
public struct JobView: Codable, Equatable, Sendable, Identifiable {
    public var job: Job
    /// "At 09:00 on Wednesday".
    public var scheduleText: String
    public var nextRun: String?
    /// The newest finished run.
    public var lastRun: Run?
    /// A run that is queued or running now.
    public var activeRun: Run?
    /// For a job with `secret_env`: the user allowed it, as it is now, to
    /// read its secrets. Nil for a job without secrets.
    public var secretsAllowed: Bool?
    /// For a job that waits for a new OK because what it runs changed: what
    /// the user allowed the last time.
    public var allowedBefore: PastApproval?
    /// For a monitor (`@always`): running, waiting, stopped and why, or off.
    public var monitor: MonitorView?

    public var id: String { job.id }

    enum CodingKeys: String, CodingKey {
        case scheduleText = "schedule_text"
        case nextRun = "next_run"
        case lastRun = "last_run"
        case activeRun = "active_run"
        case secretsAllowed = "secrets_allowed"
        case allowedBefore = "allowed_before"
        case monitor
    }

    public init(from decoder: Decoder) throws {
        job = try Job(from: decoder)
        let c = try decoder.container(keyedBy: CodingKeys.self)
        scheduleText = try c.decode(String.self, forKey: .scheduleText)
        nextRun = try c.decodeIfPresent(String.self, forKey: .nextRun)
        lastRun = try c.decodeIfPresent(Run.self, forKey: .lastRun)
        activeRun = try c.decodeIfPresent(Run.self, forKey: .activeRun)
        secretsAllowed = try c.decodeIfPresent(Bool.self, forKey: .secretsAllowed)
        allowedBefore = try c.decodeIfPresent(PastApproval.self, forKey: .allowedBefore)
        monitor = try c.decodeIfPresent(MonitorView.self, forKey: .monitor)
    }

    public func encode(to encoder: Encoder) throws {
        try job.encode(to: encoder)
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(scheduleText, forKey: .scheduleText)
        try c.encodeIfPresent(nextRun, forKey: .nextRun)
        try c.encodeIfPresent(lastRun, forKey: .lastRun)
        try c.encodeIfPresent(activeRun, forKey: .activeRun)
        try c.encodeIfPresent(secretsAllowed, forKey: .secretsAllowed)
        try c.encodeIfPresent(allowedBefore, forKey: .allowedBefore)
        try c.encodeIfPresent(monitor, forKey: .monitor)
    }
}

// MARK: - Runs

public enum Trigger: String, Codable, Sendable {
    case schedule
    case catchUp = "catch_up"
    case manual
    /// The next scheduled time, run now; `dueAt` is that time.
    case early
    /// A monitor started again after its run ended.
    case restart

    public var title: String {
        switch self {
        case .schedule: "Schedule"
        case .catchUp: "Catch-up"
        case .manual: "Manual"
        case .early: "Early"
        case .restart: "Restart"
        }
    }
}

public enum RunStatus: String, Codable, Sendable {
    case queued, running, succeeded, failed, canceled, skipped
    case timedOut = "timed_out"

    public var isFinished: Bool { self != .queued && self != .running }

    /// The run went wrong: the menu bar icon shows a warning.
    public var isFailure: Bool { self == .failed || self == .timedOut }

    public var title: String {
        switch self {
        case .queued: "Queued"
        case .running: "Running"
        case .succeeded: "Succeeded"
        case .failed: "Failed"
        case .timedOut: "Timed out"
        case .canceled: "Canceled"
        case .skipped: "Skipped"
        }
    }
}

/// The tokens of one agent run (libs/core/src/usage.rs).
public struct TokenUsage: Codable, Equatable, Sendable {
    /// Input the model read new, not from the cache.
    public var inputTokens: UInt64
    public var cacheWriteTokens: UInt64
    /// Input read from the cache: much cheaper than new input.
    public var cacheReadTokens: UInt64
    public var outputTokens: UInt64
    public var requests: UInt64
    public var models: [String]

    enum CodingKeys: String, CodingKey {
        case requests, models
        case inputTokens = "input_tokens"
        case cacheWriteTokens = "cache_write_tokens"
        case cacheReadTokens = "cache_read_tokens"
        case outputTokens = "output_tokens"
    }

    public init(inputTokens: UInt64 = 0, cacheWriteTokens: UInt64 = 0, cacheReadTokens: UInt64 = 0, outputTokens: UInt64 = 0,
                requests: UInt64 = 0, models: [String] = []) {
        self.inputTokens = inputTokens
        self.cacheWriteTokens = cacheWriteTokens
        self.cacheReadTokens = cacheReadTokens
        self.outputTokens = outputTokens
        self.requests = requests
        self.models = models
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        inputTokens = try c.decode(UInt64.self, forKey: .inputTokens)
        cacheWriteTokens = try c.decodeIfPresent(UInt64.self, forKey: .cacheWriteTokens) ?? 0
        cacheReadTokens = try c.decodeIfPresent(UInt64.self, forKey: .cacheReadTokens) ?? 0
        outputTokens = try c.decode(UInt64.self, forKey: .outputTokens)
        requests = try c.decodeIfPresent(UInt64.self, forKey: .requests) ?? 0
        models = try c.decodeIfPresent([String].self, forKey: .models) ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(inputTokens, forKey: .inputTokens)
        try c.encode(cacheWriteTokens, forKey: .cacheWriteTokens)
        try c.encode(cacheReadTokens, forKey: .cacheReadTokens)
        try c.encode(outputTokens, forKey: .outputTokens)
        try c.encode(requests, forKey: .requests)
        if !models.isEmpty { try c.encode(models, forKey: .models) }
    }

    public var total: UInt64 { inputTokens + cacheWriteTokens + cacheReadTokens + outputTokens }

    public static func + (a: TokenUsage, b: TokenUsage) -> TokenUsage {
        TokenUsage(inputTokens: a.inputTokens + b.inputTokens, cacheWriteTokens: a.cacheWriteTokens + b.cacheWriteTokens,
                   cacheReadTokens: a.cacheReadTokens + b.cacheReadTokens, outputTokens: a.outputTokens + b.outputTokens,
                   requests: a.requests + b.requests, models: a.models + b.models.filter { !a.models.contains($0) })
    }
}

/// What the job itself said about its work (`set_run_status`).
public enum ReportedStatus: String, Codable, Sendable {
    case success, error
}

public struct Reported: Codable, Equatable, Sendable {
    public var status: ReportedStatus
    /// One line for the user.
    public var note: String
    public var at: String

    public init(status: ReportedStatus, note: String = "", at: String) {
        self.status = status
        self.note = note
        self.at = at
    }

    enum CodingKeys: String, CodingKey {
        case status, note, at
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        status = try c.decode(ReportedStatus.self, forKey: .status)
        note = try c.decodeIfPresent(String.self, forKey: .note) ?? ""
        at = try c.decode(String.self, forKey: .at)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(status, forKey: .status)
        if !note.isEmpty { try c.encode(note, forKey: .note) }
        try c.encode(at, forKey: .at)
    }
}

public struct Run: Codable, Equatable, Sendable, Identifiable {
    /// `<job id>.<number>`.
    public var id: String
    public var jobId: String
    public var trigger: Trigger
    public var status: RunStatus
    public var dueAt: String?
    public var queuedAt: String
    public var startedAt: String?
    public var endedAt: String?
    public var exitCode: Int32?
    public var pid: UInt32?
    /// Absolute path of the output file.
    public var log: String?
    /// The size of the log file when the run ended.
    public var logBytes: UInt64?
    public var message: String
    /// The command that opens the run's interactive console (tmux), while a
    /// claude job runs in one.
    public var console: String?
    /// The Claude Code session id (`claude --resume <id>`), or the Codex rollout id.
    public var sessionId: String?
    /// The tokens a claude or codex run used.
    public var usage: TokenUsage?
    /// What the job said about its work, apart from the exit code.
    public var reported: Reported?
    /// What its processes used, set when it ended.
    public var resources: Resources?

    enum CodingKeys: String, CodingKey {
        case id, trigger, status, pid, log, message, console, usage, reported, resources
        case jobId = "job_id"
        case sessionId = "session_id"
        case dueAt = "due_at"
        case queuedAt = "queued_at"
        case startedAt = "started_at"
        case endedAt = "ended_at"
        case exitCode = "exit_code"
        case logBytes = "log_bytes"
    }

    public init(id: String, jobId: String, trigger: Trigger, status: RunStatus, dueAt: String? = nil, queuedAt: String,
                startedAt: String? = nil, endedAt: String? = nil, exitCode: Int32? = nil, pid: UInt32? = nil,
                log: String? = nil, logBytes: UInt64? = nil, message: String = "", console: String? = nil,
                sessionId: String? = nil, usage: TokenUsage? = nil, reported: Reported? = nil, resources: Resources? = nil) {
        self.reported = reported
        self.resources = resources
        self.sessionId = sessionId
        self.usage = usage
        self.id = id
        self.jobId = jobId
        self.trigger = trigger
        self.status = status
        self.dueAt = dueAt
        self.queuedAt = queuedAt
        self.startedAt = startedAt
        self.endedAt = endedAt
        self.exitCode = exitCode
        self.pid = pid
        self.log = log
        self.logBytes = logBytes
        self.message = message
        self.console = console
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        jobId = try c.decode(String.self, forKey: .jobId)
        trigger = try c.decode(Trigger.self, forKey: .trigger)
        status = try c.decode(RunStatus.self, forKey: .status)
        dueAt = try c.decodeIfPresent(String.self, forKey: .dueAt)
        queuedAt = try c.decode(String.self, forKey: .queuedAt)
        startedAt = try c.decodeIfPresent(String.self, forKey: .startedAt)
        endedAt = try c.decodeIfPresent(String.self, forKey: .endedAt)
        exitCode = try c.decodeIfPresent(Int32.self, forKey: .exitCode)
        sessionId = try c.decodeIfPresent(String.self, forKey: .sessionId)
        usage = try c.decodeIfPresent(TokenUsage.self, forKey: .usage)
        pid = try c.decodeIfPresent(UInt32.self, forKey: .pid)
        log = try c.decodeIfPresent(String.self, forKey: .log)
        logBytes = try c.decodeIfPresent(UInt64.self, forKey: .logBytes)
        message = try c.decodeIfPresent(String.self, forKey: .message) ?? ""
        console = try c.decodeIfPresent(String.self, forKey: .console)
        reported = try c.decodeIfPresent(Reported.self, forKey: .reported)
        resources = try c.decodeIfPresent(Resources.self, forKey: .resources)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(jobId, forKey: .jobId)
        try c.encode(trigger, forKey: .trigger)
        try c.encode(status, forKey: .status)
        try c.encodeIfPresent(dueAt, forKey: .dueAt)
        try c.encode(queuedAt, forKey: .queuedAt)
        try c.encodeIfPresent(startedAt, forKey: .startedAt)
        try c.encodeIfPresent(endedAt, forKey: .endedAt)
        try c.encodeIfPresent(exitCode, forKey: .exitCode)
        try c.encodeIfPresent(pid, forKey: .pid)
        try c.encodeIfPresent(log, forKey: .log)
        try c.encodeIfPresent(logBytes, forKey: .logBytes)
        if !message.isEmpty { try c.encode(message, forKey: .message) }
        try c.encodeIfPresent(console, forKey: .console)
        try c.encodeIfPresent(sessionId, forKey: .sessionId)
        try c.encodeIfPresent(usage, forKey: .usage)
        try c.encodeIfPresent(reported, forKey: .reported)
        try c.encodeIfPresent(resources, forKey: .resources)
    }

    /// The run went wrong: its process failed, or the job reported an error.
    public var failed: Bool { status.isFailure || reported?.status == .error }

    /// The status the app draws: a run that ended with code 0 but reported
    /// an error shows as failed.
    public var shownStatus: RunStatus { status == .succeeded && reported?.status == .error ? .failed : status }
}

// MARK: - Status and config

public struct NextRun: Codable, Equatable, Sendable {
    public var jobId: String
    public var at: String

    enum CodingKeys: String, CodingKey {
        case at
        case jobId = "job_id"
    }
}

public struct StatusResult: Codable, Equatable, Sendable {
    public var daemonVersion: String
    public var apiVersion: String
    public var pid: UInt32
    public var startedAt: String
    public var jobs: Int
    public var enabledJobs: Int
    public var running: Int
    public var queued: Int
    public var maxConcurrent: UInt32
    /// Scheduled runs do not start.
    public var paused: Bool
    public var next: NextRun?
    public var dataDir: String
    public var logsDir: String
    /// The space of the run logs. Nil from a daemon before 1.4.
    public var logs: LogUsage?
    /// Messages from runs the user has not seen. 0 from a daemon before 1.6.
    public var unreadMessages: Int

    enum CodingKeys: String, CodingKey {
        case pid, jobs, running, queued, paused, next, logs
        case unreadMessages = "unread_messages"
        case daemonVersion = "daemon_version"
        case apiVersion = "api_version"
        case startedAt = "started_at"
        case enabledJobs = "enabled_jobs"
        case maxConcurrent = "max_concurrent"
        case dataDir = "data_dir"
        case logsDir = "logs_dir"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        daemonVersion = try c.decode(String.self, forKey: .daemonVersion)
        apiVersion = try c.decode(String.self, forKey: .apiVersion)
        pid = try c.decode(UInt32.self, forKey: .pid)
        startedAt = try c.decode(String.self, forKey: .startedAt)
        jobs = try c.decode(Int.self, forKey: .jobs)
        enabledJobs = try c.decode(Int.self, forKey: .enabledJobs)
        running = try c.decode(Int.self, forKey: .running)
        queued = try c.decode(Int.self, forKey: .queued)
        maxConcurrent = try c.decode(UInt32.self, forKey: .maxConcurrent)
        // A 1.0 daemon does not send it.
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        next = try c.decodeIfPresent(NextRun.self, forKey: .next)
        dataDir = try c.decode(String.self, forKey: .dataDir)
        logsDir = try c.decode(String.self, forKey: .logsDir)
        logs = try c.decodeIfPresent(LogUsage.self, forKey: .logs)
        unreadMessages = try c.decodeIfPresent(Int.self, forKey: .unreadMessages) ?? 0
    }
}

public struct LogUsage: Codable, Equatable, Sendable {
    public var bytes: UInt64
    public var files: Int
    /// Over it, the oldest logs are deleted.
    public var budgetBytes: UInt64
    /// The job whose logs use the most space.
    public var largestJob: String?
    public var largestJobBytes: UInt64

    public init(bytes: UInt64, files: Int, budgetBytes: UInt64, largestJob: String? = nil, largestJobBytes: UInt64 = 0) {
        self.bytes = bytes
        self.files = files
        self.budgetBytes = budgetBytes
        self.largestJob = largestJob
        self.largestJobBytes = largestJobBytes
    }

    enum CodingKeys: String, CodingKey {
        case bytes, files
        case budgetBytes = "budget_bytes"
        case largestJob = "largest_job"
        case largestJobBytes = "largest_job_bytes"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        bytes = try c.decode(UInt64.self, forKey: .bytes)
        files = try c.decode(Int.self, forKey: .files)
        budgetBytes = try c.decode(UInt64.self, forKey: .budgetBytes)
        largestJob = try c.decodeIfPresent(String.self, forKey: .largestJob)
        largestJobBytes = try c.decodeIfPresent(UInt64.self, forKey: .largestJobBytes) ?? 0
    }
}

public struct Config: Codable, Equatable, Sendable {
    public static let defaultLogBudgetMB: UInt32 = 500

    public var maxConcurrent: UInt32
    /// The space for run logs, in MB (1024 * 1024 bytes).
    public var logBudgetMB: UInt32
    /// No scheduled run starts; a run someone asks for still does.
    public var paused: Bool
    /// The last resume. Times before it are not caught up.
    public var resumedAt: String?

    public init(maxConcurrent: UInt32, logBudgetMB: UInt32 = Config.defaultLogBudgetMB, paused: Bool = false, resumedAt: String? = nil) {
        self.maxConcurrent = maxConcurrent
        self.logBudgetMB = logBudgetMB
        self.paused = paused
        self.resumedAt = resumedAt
    }

    enum CodingKeys: String, CodingKey {
        case paused
        case maxConcurrent = "max_concurrent"
        case logBudgetMB = "log_budget_mb"
        case resumedAt = "resumed_at"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        maxConcurrent = try c.decode(UInt32.self, forKey: .maxConcurrent)
        // A daemon before 1.4 keeps a number of runs instead.
        logBudgetMB = try c.decodeIfPresent(UInt32.self, forKey: .logBudgetMB) ?? Self.defaultLogBudgetMB
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        resumedAt = try c.decodeIfPresent(String.self, forKey: .resumedAt)
    }
}

public struct SetConfigParams: Codable, Equatable, Sendable {
    public var maxConcurrent: UInt32?
    public var logBudgetMB: UInt32?
    /// Pause (true) or resume (false) every schedule.
    public var paused: Bool?

    public init(maxConcurrent: UInt32? = nil, logBudgetMB: UInt32? = nil, paused: Bool? = nil) {
        self.maxConcurrent = maxConcurrent
        self.logBudgetMB = logBudgetMB
        self.paused = paused
    }

    enum CodingKeys: String, CodingKey {
        case paused
        case maxConcurrent = "max_concurrent"
        case logBudgetMB = "log_budget_mb"
    }
}

// MARK: - Params and results

public struct ListJobsResult: Codable, Equatable, Sendable {
    public var jobs: [JobView]
}

public struct IdParams: Codable, Equatable, Sendable {
    public var id: String

    public init(id: String) { self.id = id }
}

public struct SetJobParams: Codable, Equatable, Sendable {
    public var job: Job
    /// Without it an existing id is an error.
    public var replace: Bool

    public init(job: Job, replace: Bool) {
        self.job = job
        self.replace = replace
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        job = try c.decode(Job.self, forKey: .job)
        replace = try c.decodeIfPresent(Bool.self, forKey: .replace) ?? false
    }

    enum CodingKeys: String, CodingKey {
        case job, replace
    }
}

public struct SetJobResult: Codable, Equatable, Sendable {
    public var job: JobView
    public var created: Bool
    /// Secrets in `secret_env` that are not set yet: runs fail until the
    /// user sets them.
    public var missingSecrets: [MissingSecret]

    enum CodingKeys: String, CodingKey {
        case job, created
        case missingSecrets = "missing_secrets"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        job = try c.decode(JobView.self, forKey: .job)
        created = try c.decode(Bool.self, forKey: .created)
        missingSecrets = try c.decodeIfPresent([MissingSecret].self, forKey: .missingSecrets) ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(job, forKey: .job)
        try c.encode(created, forKey: .created)
        if !missingSecrets.isEmpty { try c.encode(missingSecrets, forKey: .missingSecrets) }
    }
}

public struct MissingSecret: Codable, Equatable, Sendable {
    public var name: String
    /// The variable in `secret_env` that wants it.
    public var env: String
    /// For the user to run in a terminal: `localcron secret set github-token`.
    public var setCommand: String

    enum CodingKeys: String, CodingKey {
        case name, env
        case setCommand = "set_command"
    }
}

public struct JobResult: Codable, Equatable, Sendable {
    public var job: JobView
}

public struct RemoveJobResult: Codable, Equatable, Sendable {
    public var removed: Bool
}

public struct SetJobEnabledParams: Codable, Equatable, Sendable {
    public var id: String
    public var enabled: Bool

    public init(id: String, enabled: Bool) {
        self.id = id
        self.enabled = enabled
    }
}

public struct RunJobParams: Codable, Equatable, Sendable {
    public var id: String
    /// Run the next scheduled time now: it does not run again at its time.
    public var early: Bool

    public init(id: String, early: Bool = false) {
        self.id = id
        self.early = early
    }

    enum CodingKeys: String, CodingKey {
        case id, early
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        early = try c.decodeIfPresent(Bool.self, forKey: .early) ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        if early { try c.encode(early, forKey: .early) }
    }
}

public struct RunResult: Codable, Equatable, Sendable {
    public var run: Run
}

public struct CancelRunParams: Codable, Equatable, Sendable {
    public var runId: String
    /// SIGKILL now, also for a run that is already stopping.
    public var force: Bool

    public init(runId: String, force: Bool = false) {
        self.runId = runId
        self.force = force
    }

    enum CodingKeys: String, CodingKey {
        case force
        case runId = "run_id"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runId = try c.decode(String.self, forKey: .runId)
        force = try c.decodeIfPresent(Bool.self, forKey: .force) ?? false
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(runId, forKey: .runId)
        if force { try c.encode(force, forKey: .force) }
    }
}

public struct CancelRunResult: Codable, Equatable, Sendable {
    /// False when the run had already finished, or was already being
    /// stopped (killed, with `force`).
    public var canceled: Bool
    public var run: Run
}

public struct ListRunsParams: Codable, Equatable, Sendable {
    public var jobId: String?
    public var limit: Int?

    public init(jobId: String? = nil, limit: Int? = nil) {
        self.jobId = jobId
        self.limit = limit
    }

    enum CodingKeys: String, CodingKey {
        case limit
        case jobId = "job_id"
    }
}

public struct ListRunsResult: Codable, Equatable, Sendable {
    public var runs: [Run]
}

public struct GetRunLogParams: Codable, Equatable, Sendable {
    public var runId: String
    public var maxBytes: UInt64?

    public init(runId: String, maxBytes: UInt64? = nil) {
        self.runId = runId
        self.maxBytes = maxBytes
    }

    enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case maxBytes = "max_bytes"
    }
}

public struct GetRunLogResult: Codable, Equatable, Sendable {
    public var run: Run
    public var text: String
    /// The file is longer than `text`: only its end is here.
    public var truncated: Bool
    public var size: UInt64
}

/// What the processes of a run used, summed over the whole run.
public struct Resources: Codable, Equatable, Sendable {
    /// CPU time of all its processes, user and system.
    public var cpuSecs: Double
    /// The highest sample, in percent of one core.
    public var peakCpu: Double
    /// Bytes, as Activity Monitor's Memory column, summed over the processes.
    public var peakMem: UInt64
    public var readBytes: UInt64
    public var writtenBytes: UInt64
    public var peakProcs: UInt32
    public var samples: UInt32

    enum CodingKeys: String, CodingKey {
        case samples
        case cpuSecs = "cpu_secs"
        case peakCpu = "peak_cpu"
        case peakMem = "peak_mem"
        case readBytes = "read_bytes"
        case writtenBytes = "written_bytes"
        case peakProcs = "peak_procs"
    }

    public init(cpuSecs: Double = 0, peakCpu: Double = 0, peakMem: UInt64 = 0, readBytes: UInt64 = 0, writtenBytes: UInt64 = 0,
                peakProcs: UInt32 = 0, samples: UInt32 = 0) {
        self.cpuSecs = cpuSecs
        self.peakCpu = peakCpu
        self.peakMem = peakMem
        self.readBytes = readBytes
        self.writtenBytes = writtenBytes
        self.peakProcs = peakProcs
        self.samples = samples
    }
}

/// The processes of a run at one moment.
public struct MetricSample: Codable, Equatable, Sendable {
    /// Seconds since the run started.
    public var t: Double
    /// Since the sample before, in percent of one core: 250 is 2.5 cores.
    public var cpu: Double
    /// Bytes.
    public var mem: UInt64
    /// Bytes per second.
    public var read: Double
    public var write: Double
    public var procs: UInt32

    public init(t: Double, cpu: Double = 0, mem: UInt64 = 0, read: Double = 0, write: Double = 0, procs: UInt32 = 0) {
        self.t = t
        self.cpu = cpu
        self.mem = mem
        self.read = read
        self.write = write
        self.procs = procs
    }
}

public struct GetRunMetricsParams: Codable, Equatable, Sendable {
    public var runId: String
    public var maxPoints: Int?

    public init(runId: String, maxPoints: Int? = nil) {
        self.runId = runId
        self.maxPoints = maxPoints
    }

    enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case maxPoints = "max_points"
    }
}

public struct GetRunMetricsResult: Codable, Equatable, Sendable {
    public var run: Run
    /// Seconds between two samples, before any join.
    public var intervalSecs: Double
    /// Oldest first.
    public var samples: [MetricSample]

    enum CodingKeys: String, CodingKey {
        case run, samples
        case intervalSecs = "interval_secs"
    }
}

public struct PreviewScheduleParams: Codable, Equatable, Sendable {
    public var schedule: String
    public var count: Int?

    public init(schedule: String, count: Int? = nil) {
        self.schedule = schedule
        self.count = count
    }
}

public struct PreviewScheduleResult: Codable, Equatable, Sendable {
    public var description: String
    public var next: [String]
}

// MARK: - Messages

/// A message from a run to the user.
public struct Message: Codable, Equatable, Sendable, Identifiable {
    public var id: UInt64
    public var jobId: String
    public var runId: String
    public var at: String
    public var text: String
    /// The user has seen it.
    public var read: Bool

    public init(id: UInt64, jobId: String, runId: String, at: String, text: String, read: Bool = false) {
        self.id = id
        self.jobId = jobId
        self.runId = runId
        self.at = at
        self.text = text
        self.read = read
    }

    enum CodingKeys: String, CodingKey {
        case id, at, text, read
        case jobId = "job_id"
        case runId = "run_id"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UInt64.self, forKey: .id)
        jobId = try c.decode(String.self, forKey: .jobId)
        runId = try c.decode(String.self, forKey: .runId)
        at = try c.decode(String.self, forKey: .at)
        text = try c.decode(String.self, forKey: .text)
        read = try c.decodeIfPresent(Bool.self, forKey: .read) ?? false
    }
}

public struct SendMessageParams: Codable, Equatable, Sendable {
    public var runId: String
    public var text: String

    enum CodingKeys: String, CodingKey {
        case text
        case runId = "run_id"
    }
}

public struct MessageResult: Codable, Equatable, Sendable {
    public var message: Message
}

public struct SetRunStatusParams: Codable, Equatable, Sendable {
    public var runId: String
    public var status: ReportedStatus
    public var note: String

    enum CodingKeys: String, CodingKey {
        case status, note
        case runId = "run_id"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runId = try c.decode(String.self, forKey: .runId)
        status = try c.decode(ReportedStatus.self, forKey: .status)
        note = try c.decodeIfPresent(String.self, forKey: .note) ?? ""
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(runId, forKey: .runId)
        try c.encode(status, forKey: .status)
        if !note.isEmpty { try c.encode(note, forKey: .note) }
    }
}

public struct ListMessagesParams: Codable, Equatable, Sendable {
    public var limit: Int?

    public init(limit: Int? = nil) { self.limit = limit }
}

public struct ListMessagesResult: Codable, Equatable, Sendable {
    /// Newest first.
    public var messages: [Message]
    public var unread: Int
}

/// `read_messages` and `remove_messages`. Nil `ids`: every message.
public struct MessageIdsParams: Codable, Equatable, Sendable {
    public var ids: [UInt64]?

    public init(ids: [UInt64]? = nil) { self.ids = ids }
}

public struct MessagesChangedResult: Codable, Equatable, Sendable {
    public var changed: Int
    public var unread: Int
}

// MARK: - Secrets

public enum SecretState: String, Codable, Sendable {
    /// The daemon can read the value.
    case ok
    /// No value in the Keychain.
    case missing
    /// The Keychain needs a dialog to give the value.
    case unreadable
}

/// A secret without its value. No reply has the value.
public struct SecretInfo: Codable, Equatable, Sendable, Identifiable {
    public var name: String
    /// How to get a new value: where, which scopes, the expiry.
    public var description: String
    public var updatedAt: String
    public var state: SecretState
    /// Why the state is not ok.
    public var message: String
    /// The jobs that name it in `secret_env`.
    public var usedBy: [String]
    /// For the user to run in a terminal to set a new value.
    public var setCommand: String

    public var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, description, state, message
        case updatedAt = "updated_at"
        case usedBy = "used_by"
        case setCommand = "set_command"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        description = try c.decodeIfPresent(String.self, forKey: .description) ?? ""
        updatedAt = try c.decode(String.self, forKey: .updatedAt)
        state = try c.decode(SecretState.self, forKey: .state)
        message = try c.decodeIfPresent(String.self, forKey: .message) ?? ""
        usedBy = try c.decodeIfPresent([String].self, forKey: .usedBy) ?? []
        setCommand = try c.decode(String.self, forKey: .setCommand)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(name, forKey: .name)
        if !description.isEmpty { try c.encode(description, forKey: .description) }
        try c.encode(updatedAt, forKey: .updatedAt)
        try c.encode(state, forKey: .state)
        if !message.isEmpty { try c.encode(message, forKey: .message) }
        if !usedBy.isEmpty { try c.encode(usedBy, forKey: .usedBy) }
        try c.encode(setCommand, forKey: .setCommand)
    }
}

public struct ListSecretsResult: Codable, Equatable, Sendable {
    public var secrets: [SecretInfo]
}

/// Without `value` only the description changes. The value goes to the
/// daemon, which stores it in the Keychain; it is never in a reply.
public struct SetSecretParams: Codable, Equatable, Sendable, CustomDebugStringConvertible {
    public var name: String
    public var value: String?
    public var description: String?

    public init(name: String, value: String? = nil, description: String? = nil) {
        self.name = name
        self.value = value
        self.description = description
    }

    enum CodingKeys: String, CodingKey {
        case name, value, description
    }

    // Used by print and string interpolation too (the type has no
    // CustomStringConvertible: `description` is a field). Never the value.
    public var debugDescription: String { "SetSecretParams(name: \(name), value: \(value == nil ? "nil" : "<hidden>"))" }
}

public struct SetSecretResult: Codable, Equatable, Sendable {
    public var secret: SecretInfo
    public var created: Bool
}

public struct NameParams: Codable, Equatable, Sendable {
    public var name: String

    public init(name: String) {
        self.name = name
    }
}

public struct RemoveSecretResult: Codable, Equatable, Sendable {
    public var removed: Bool
    /// Jobs that still name it.
    public var usedBy: [String]

    enum CodingKeys: String, CodingKey {
        case removed
        case usedBy = "used_by"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        removed = try c.decode(Bool.self, forKey: .removed)
        usedBy = try c.decodeIfPresent([String].self, forKey: .usedBy) ?? []
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(removed, forKey: .removed)
        if !usedBy.isEmpty { try c.encode(usedBy, forKey: .usedBy) }
    }
}

/// Sent after the user confirmed: the job as the user saw it. The daemon
/// refuses it when what the job runs has changed since, and accepts it only
/// from this app.
public struct AllowJobSecretsParams: Codable, Equatable, Sendable {
    public var job: Job

    public init(job: Job) {
        self.job = job
    }
}
