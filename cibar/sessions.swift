import Foundation

/// Which AI session harness starts sessions for failing jobs.
enum Harness: String, Codable, Equatable, CaseIterable {
    case claude
    case codex
    case gemini

    var displayName: String {
        switch self {
        case .gemini: "Gemini"
        case .codex: "Codex"
        case .claude: "Claude"
        }
    }
}

/// The events that start runs of what the repository's own people wrote, on
/// their own branches. Other events, such as `pull_request_target` or
/// `issue_comment`, run for strangers, who could word what goes into a
/// request.
let trustedEvents: Set<String> = [
    "push", "pull_request", "merge_group", "schedule", "workflow_dispatch", "workflow_run",
    "repository_dispatch",
]

/// What cibar does about a job that failed on a default branch: start a
/// session with a request, or start none, for a reason short enough to show
/// beside the job. cibar starts none only for what it knows for certain:
/// that strangers could word the request, that it was told not to, or that
/// it cannot. What it can only guess at, such as whether the job failed
/// because another did, goes into the request, for the session to look into.
enum Response: Equatable {
    case start(SessionRequest)
    case skip(String, harness: Harness? = nil)
}

/// What a delivery calls for, on repositories' default branches alone,
/// since a pull request's runs are its author's to look after: for each
/// failure, its response; and a plane for each workflow that turned in a run
/// that a push started, with its banner's text.
func responses(to changes: Changes, sessions: SessionSettings?, paused: Bool = false, records: [SessionRecord] = [])
    -> (sessions: [(job: JobKey, response: Response)], planes: [(text: String, red: Bool)]) {
    let starts = changes.failures.filter(\.context.onDefaultBranch).map { failure in
        (JobKey(workflowBranch: failure.context.workflowBranch, job: failure.job),
         response(to: failure, sessions: sessions, paused: paused, records: records))
    }
    let planes = changes.turns.filter { $0.onDefaultBranch && $0.event == "push" }.map { turn in
        ("\(turn.workflowBranch.repositoryName) \(turn.workflowBranch.workflow)"
            + (turn.red ? " is red" : " is green"), turn.red)
    }
    return (starts, planes)
}

/// What a failure calls for: a session, given `sessions` and unless `paused`,
/// whose report names the sessions already started for the branch's other
/// failures, of the `records`; or a reason for none.
func response(to failure: Failure, sessions: SessionSettings?, paused: Bool = false, records: [SessionRecord] = [])
    -> Response {
    let context = failure.context
    if context.fromFork {
        return .skip("from a fork")
    }
    if !trustedEvents.contains(context.event) {
        // Strangers start runs of these, and could word the request.
        return .skip("started by \(context.event)")
    }
    guard let sessions else {
        return .skip("sessions not set up")
    }
    guard !paused else {
        return .skip("\(sessions.harness.displayName) paused", harness: sessions.harness)
    }
    let prompt = expand(sessions.prompt, for: failure, records: records)
    return prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        ? .skip("request is empty")
        : .start(SessionRequest(target: "\(context.workflowBranch.title): \(describe(job: failure.job))",
                                prompt: prompt, folder: sessions.folder))
}

/// The session that sending `job` by hand starts, whether or not
/// automatic sessions are paused, if the job last failed on a default branch,
/// cibar has session settings, no session has been started for it, of the
/// `records`, and the failure would call for one were sessions not paused.
func handSentRequest(for job: JobKey, in watch: Watch, sessions: SessionSettings?, records: [SessionRecord])
    -> SessionRequest? {
    guard records.last(where: { $0.job == job })?.sessionID == nil,
          let failure = watch.failure(of: job.job, on: job.workflowBranch), failure.context.onDefaultBranch,
          case .start(let request) = response(to: failure, sessions: sessions, records: records) else { return nil }
    return request
}

/// The name a request gives a job; a run that failed as a whole is not one.
func describe(job: String) -> String {
    job == wholeWorkflow ? "(the run failed without a job failing)" : job
}

/// What went wrong, for the request: the job that failed and its page;
/// every job failing on the branch, its page, and the session already
/// started for it, of the `records`, if any; the jobs of the run that failed
/// before this one was made, which it may need; the run of the same workflow
/// that passed the same commit, if one did; the commit; and what started the run.
func failureReport(_ failure: Failure, records: [SessionRecord] = []) -> String {
    let context = failure.context
    var lines = ["Failed: \(describe(job: failure.job)): \(failure.url)", "Failing on this branch:"]
    for failing in context.failures {
        let record = records.last { $0.job == JobKey(workflowBranch: context.workflowBranch, job: failing.name) }
        var note = ""
        if let id = record?.sessionID {
            let harness = record?.harness ?? .codex
            let target = record?.url?.absoluteString ?? id
            note = " (already sent to a \(harness.displayName) session: \(target))"
        }
        lines.append("- \(describe(job: failing.name)): \(failing.url)" + note)
    }
    if !failure.failedBefore.isEmpty {
        lines.append("Failed earlier in the same run, before this job was made, so this job may need them: "
                     + failure.failedBefore.map(describe(job:)).joined(separator: ", "))
    }
    if let passed = failure.passedURL {
        lines.append("The same workflow passed the same commit on this branch: \(passed)")
    }
    lines.append("Commit: \(context.sha)")
    lines.append("Started by: \(context.event)")
    return lines.joined(separator: "\n")
}

/// Replaces each placeholder in `template` once, leaving other text alone and
/// not looking for placeholders in what it puts in.
func expand(_ template: String, for failure: Failure, records: [SessionRecord] = []) -> String {
    let context = failure.context
    let workflowBranch = context.workflowBranch
    let values = [
        "{repository}": workflowBranch.repository,
        "{branch}": workflowBranch.branch,
        "{workflow}": workflowBranch.workflow,
        "{job}": describe(job: failure.job),
        "{job_url}": failure.url,
        "{event}": context.event,
        "{sha}": context.sha,
        "{run_url}": context.runURL,
        "{checks_url}": "https://github.com/\(workflowBranch.repository)/commit/\(context.sha)/checks",
        "{report}": failureReport(failure, records: records),
    ]
    var remaining = template[...]
    var result = ""
    while let start = remaining.firstIndex(of: "{") {
        result += remaining[..<start]
        if let (token, value) = values.first(where: { remaining[start...].hasPrefix($0.key) }) {
            result += value
            remaining = remaining[remaining.index(start, offsetBy: token.count)...]
        } else {
            result += "{"
            remaining = remaining[remaining.index(after: start)...]
        }
    }
    return result + remaining
}

// MARK: - Sessions

/// A job of a workflow on a branch.
struct JobKey: Hashable, Codable {
    var workflowBranch: WorkflowBranch
    var job: String
}

/// What cibar did about a job that failed on a default branch, when, and on
/// which harness: started a session with its identifier, or started none,
/// for a reason.
struct SessionRecord: Equatable {
    enum Outcome: Codable, Equatable {
        case sent(id: String)
        case notSent(reason: String)

        private enum CodingKeys: String, CodingKey {
            case sent, notSent
        }

        private struct Sent: Codable {
            var id: String?
            var thread: String?
        }

        private struct NotSent: Codable {
            var reason: String
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            if container.contains(.sent) {
                let sent = try container.decode(Sent.self, forKey: .sent)
                guard let id = sent.id ?? sent.thread else {
                    throw DecodingError.dataCorruptedError(
                        forKey: .sent, in: container, debugDescription: "missing session identifier")
                }
                self = .sent(id: id)
            } else if container.contains(.notSent) {
                self = .notSent(reason: try container.decode(NotSent.self, forKey: .notSent).reason)
            } else {
                throw DecodingError.dataCorrupted(
                    DecodingError.Context(codingPath: decoder.codingPath, debugDescription: "unknown outcome"))
            }
        }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            switch self {
            case .sent(let id):
                try container.encode(Sent(id: id), forKey: .sent)
            case .notSent(let reason):
                try container.encode(NotSent(reason: reason), forKey: .notSent)
            }
        }
    }

    var job: JobKey
    var at: Date
    var harness: Harness?
    var outcome: Outcome

    /// The session identifier, if a session was started.
    var sessionID: String? {
        guard case .sent(let id) = outcome else { return nil }
        return id
    }

    /// What opens the session in its app, when that app has a deep-link URL:
    /// the Codex app's link to a thread, or the Claude app's link that
    /// imports a session, which shows one it already has.
    var url: URL? {
        guard let id = sessionID else { return nil }
        switch harness ?? .codex {
        case .codex:
            return id.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed)
                .flatMap { URL(string: "codex://threads/\($0)") }
        case .claude:
            return URL(string: "claude://resume?session=\(id.trimmingPrefix("local_"))")
        case .gemini:
            return nil
        }
    }
}

extension SessionRecord: Codable {
    private enum CodingKeys: String, CodingKey {
        case job, at, harness, outcome
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        job = try container.decode(JobKey.self, forKey: .job)
        at = try container.decode(Date.self, forKey: .at)
        outcome = try container.decode(Outcome.self, forKey: .outcome)
        // Legacy Codex-only records omitted the harness key.
        if container.contains(.harness) {
            harness = try container.decodeIfPresent(Harness.self, forKey: .harness)
        } else {
            harness = .codex
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(job, forKey: .job)
        try container.encode(at, forKey: .at)
        try container.encode(harness, forKey: .harness)
        try container.encode(outcome, forKey: .outcome)
    }
}

/// What a session is asked to do, what it is for, which names it, and the
/// folder it starts in.
struct SessionRequest: Equatable {
    var target: String
    var prompt: String
    var folder: URL
}
