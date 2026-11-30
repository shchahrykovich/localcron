import Foundation
import XCTest
@testable import LocalCronKit

/// Today is Friday 30 October 2026, 10:40, in UTC.
let testNow = ApiDate.parse("2026-10-30T10:40:00Z")!

var utcCalendar: Calendar {
    var c = Calendar(identifier: .gregorian)
    c.timeZone = TimeZone(identifier: "UTC")!
    return c
}

func makeRun(_ id: String, _ status: RunStatus, trigger: Trigger = .schedule, start: String?, end: String? = nil,
             exit: Int32? = nil, message: String = "", due: String? = nil) -> Run {
    Run(id: id, jobId: String(id.split(separator: ".")[0]), trigger: trigger, status: status, dueAt: due,
        queuedAt: start ?? end ?? "2026-10-30T00:00:00Z", startedAt: start, endedAt: end, exitCode: exit, message: message)
}

final class RunTextTests: XCTestCase {
    private func line(_ run: Run) -> String { RunText.line(run, now: testNow, calendar: utcCalendar).text }

    func testEachStatusInWords() {
        XCTAssertEqual(line(makeRun("deps.1", .running, trigger: .manual, start: "2026-10-30T10:36:48Z")), "Working for 3 min 12 s")
        XCTAssertEqual(RunText.line(makeRun("deps.1", .running, start: "2026-10-30T10:36:48Z"), now: testNow).tone, .accent)
        XCTAssertEqual(line(makeRun("pr.1", .succeeded, start: "2026-10-30T10:00:00Z", end: "2026-10-30T10:06:40Z", exit: 0)),
                       "Succeeded in 6 min 40 s")
        XCTAssertEqual(line(makeRun("pr.2", .succeeded, trigger: .catchUp, start: "2026-10-30T08:14:00Z", end: "2026-10-30T08:19:02Z",
                                    exit: 0, due: "2026-10-30T08:00:00Z")),
                       "Due at 08:00, the Mac was asleep. Succeeded in 5 min 2 s")
        XCTAssertEqual(line(makeRun("nt.1", .failed, start: "2026-10-30T02:00:00Z", end: "2026-10-30T02:01:48Z", exit: 2)),
                       "Failed with exit code 2 after 1 min 48 s")
        let notStarted = makeRun("digest.1", .failed, start: nil, end: "2026-10-30T08:30:00Z",
                                 message: "you have not allowed its secrets yet")
        XCTAssertEqual(line(notStarted), "Did not start: you have not allowed its secrets yet")
        XCTAssertEqual(RunText.line(notStarted).tone, .danger)
        XCTAssertEqual(line(makeRun("pr.3", .timedOut, start: "2026-10-29T16:00:00Z", end: "2026-10-29T17:00:00Z")),
                       "Stopped after 60 min, its time limit")
        XCTAssertEqual(line(makeRun("b.1", .canceled, start: "2026-10-29T15:30:00Z", end: "2026-10-29T15:30:12Z", message: "canceled")),
                       "Stopped by you after 12 s")
        XCTAssertEqual(line(makeRun("b.2", .canceled, start: nil, end: "2026-10-29T15:30:00Z", message: "LocalCron was paused")),
                       "Stopped: LocalCron was paused")
        XCTAssertEqual(line(makeRun("b.3", .skipped, start: nil, end: "2026-10-29T15:30:00Z", message: "run b.2 was still running")),
                       "Did not start: run b.2 was still running")
    }

    func testTheChipSaysWhoStartedTheRun() {
        XCTAssertEqual(RunText.chip(makeRun("a.1", .running, trigger: .manual, start: nil)), "Run by you")
        XCTAssertEqual(RunText.chip(makeRun("a.1", .running, trigger: .catchUp, start: nil)), "Caught up")
        XCTAssertNil(RunText.chip(makeRun("a.1", .running, start: nil)))
        XCTAssertEqual(RunText.startedBy(makeRun("a.1", .failed, start: nil), scheduleText: "Every day at 02:00"),
                       "The schedule, every day at 02:00")
    }

    func testRunsGroupByDayNewestFirst() {
        let runs = [makeRun("a.3", .running, start: "2026-10-30T10:37:00Z"),
                    makeRun("a.2", .succeeded, start: "2026-10-30T02:00:00Z"),
                    makeRun("a.1", .succeeded, start: "2026-10-29T18:00:00Z"),
                    makeRun("a.0", .failed, start: "2026-10-27T09:00:00Z")]
        let days = RunGroups.byDay(runs, now: testNow, calendar: utcCalendar)
        XCTAssertEqual(days.map(\.title), ["Today, Friday 30 October", "Yesterday", "Tuesday 27 October"])
        XCTAssertEqual(days[0].runs.map(\.id), ["a.3", "a.2"])
        XCTAssertEqual(RunGroups.count(1), "1 run")
        XCTAssertEqual(runs.filter(RunFilter.failed.matches).map(\.id), ["a.0"])
        XCTAssertEqual(runs.filter(RunFilter.working.matches).map(\.id), ["a.3"])
    }

    func testTheFilterKeepsMatchingJobsInOrder() {
        let runs = [makeRun("deps-check.2", .failed, start: "2026-10-30T10:00:00Z"),
                    makeRun("wiki-drafts.5", .succeeded, start: "2026-10-30T09:00:00Z"),
                    makeRun("deps-check.1", .succeeded, start: "2026-10-30T08:00:00Z")]
        XCTAssertEqual(RunFilter.all.apply(runs, query: "").map(\.id), ["deps-check.2", "wiki-drafts.5", "deps-check.1"])
        XCTAssertEqual(RunFilter.all.apply(runs, query: " DEPS ").map(\.id), ["deps-check.2", "deps-check.1"])
        XCTAssertEqual(RunFilter.failed.apply(runs, query: "deps").map(\.id), ["deps-check.2"])
        XCTAssertEqual(RunFilter.failed.apply(runs, query: "wiki").map(\.id), [])
    }

    func testJobsAreOneListAcrossFolders() throws {
        func job(_ id: String, dir: String, enabled: Bool = true, running: Bool = false, next: String? = nil) throws -> JobView {
            let active = running ? #","active_run":{"id":"\#(id).1","job_id":"\#(id)","trigger":"manual","status":"running","queued_at":"2026-10-30T10:00:00Z"}"# : ""
            let nextJSON = next.map { #","next_run":"\#($0)""# } ?? ""
            let json = #"{"id":"\#(id)","schedule":"@daily","kind":"shell","command":"true","dir":"\#(dir)","enabled":\#(enabled),"schedule_text":"Every day"\#(active)\#(nextJSON)}"#
            return try Api.decoder.decode(JobView.self, from: Data(json.utf8))
        }
        let jobs = [try job("pr-review", dir: "/Users/me/Projects/shop", next: "2026-10-30T12:00:00Z"),
                    try job("nightly", dir: "/Users/me/Projects/shop", next: "2026-10-31T02:00:00Z"),
                    try job("notes", dir: "/Users/me/notes", enabled: false),
                    try job("deps", dir: "/Users/me/Projects/shop", running: true),
                    try job("journal", dir: "/Users/me/notes", next: "2026-10-30T20:00:00Z")]
        // Not grouped by folder: running first, then the soonest, then off.
        XCTAssertEqual(JobGroups.ordered(jobs).map(\.id), ["deps", "pr-review", "journal", "nightly", "notes"])
        XCTAssertEqual(JobGroups.tilde("/Users/me", home: "/Users/me"), "~")
        XCTAssertEqual(JobGroups.tilde("/tmp/x", home: "/Users/me"), "/tmp/x")
    }

    func testTheJobFilterKeepsMatchingJobsInOrder() throws {
        func job(_ id: String) throws -> JobView {
            let json = #"{"id":"\#(id)","schedule":"@daily","kind":"shell","command":"true","dir":"/tmp","enabled":true,"schedule_text":"Every day"}"#
            return try Api.decoder.decode(JobView.self, from: Data(json.utf8))
        }
        let jobs = [try job("wiki-drafts"), try job("apple-books-charts"), try job("apple-books-compact")]
        XCTAssertEqual(JobGroups.filter(jobs, query: "").map(\.id), ["wiki-drafts", "apple-books-charts", "apple-books-compact"])
        XCTAssertEqual(JobGroups.filter(jobs, query: " BOOKS ").map(\.id), ["apple-books-charts", "apple-books-compact"])
        XCTAssertEqual(JobGroups.filter(jobs, query: "deps").map(\.id), [])
    }

    func testTextForTimesAndSizes() {
        let cal = utcCalendar
        XCTAssertEqual(Formatting.soon(ApiDate.parse("2026-10-30T12:00:00Z")!, now: testNow, calendar: cal), "12:00, in 1 h 20 min")
        XCTAssertEqual(Formatting.soon(ApiDate.parse("2026-10-31T02:00:00Z")!, now: testNow, calendar: cal), "tomorrow 02:00")
        XCTAssertEqual(Formatting.soon(ApiDate.parse("2026-11-02T09:00:00Z")!, now: testNow, calendar: cal), "Monday 09:00")
        XCTAssertEqual(Formatting.soon(ApiDate.parse("2026-11-12T09:00:00Z")!, now: testNow, calendar: cal), "12 Nov 09:00")
        XCTAssertEqual(Formatting.left(20 * 60), "in 20 min")
        XCTAssertEqual(Formatting.left(3 * 3600), "in 3 h")
        XCTAssertEqual(Formatting.left(10), "in 1 min")
        XCTAssertEqual(Formatting.when(ApiDate.parse("2026-10-30T02:00:00Z")!, now: testNow, calendar: cal), "02:00")
        XCTAssertEqual(Formatting.when(ApiDate.parse("2026-10-29T18:00:00Z")!, now: testNow, calendar: cal), "yesterday 18:00")
        XCTAssertEqual(Formatting.bytes(820), "820 bytes")
        XCTAssertEqual(Formatting.bytes(38 * 1024 * 1024 + 1000), "38 MB")
        XCTAssertEqual(Formatting.bytes(1024 * 1024 * 1024), "1 GB")
        XCTAssertEqual(Formatting.bytes(1536 * 1024 * 1024), "1.5 GB")
    }
    func testAReportedStatusIsShownNextToTheExitCode() {
        func text(_ run: Run) -> String { RunText.line(run, now: testNow, calendar: utcCalendar).text }
        var run = makeRun("backup.3", .succeeded, start: "2026-10-30T10:00:00Z", end: "2026-10-30T10:06:40Z", exit: 0)
        run.reported = Reported(status: .error, note: "3 files were not copied", at: "2026-10-30T10:06:39Z")
        XCTAssertEqual(RunText.line(run, now: testNow).text, "Reported an error: 3 files were not copied")
        XCTAssertEqual(RunText.line(run, now: testNow).tone, .danger)
        XCTAssertTrue(run.failed)
        XCTAssertTrue(RunFilter.failed.matches(run))
        XCTAssertEqual(run.shownStatus, .failed, "the symbol and the calendar show a failure")
        XCTAssertEqual(RunMark(run), .failed)
        run.reported = Reported(status: .error, at: "2026-10-30T10:06:39Z")
        XCTAssertEqual(text(run), "Reported an error")
        run.reported = Reported(status: .success, note: "120 files copied", at: "2026-10-30T10:06:39Z")
        XCTAssertEqual(text(run), "Succeeded in 6 min 40 s: 120 files copied")
        XCTAssertEqual(run.shownStatus, .succeeded)
        XCTAssertFalse(run.failed)
        // A process that failed stays failed, whatever the job said.
        var failed = makeRun("backup.4", .failed, start: "2026-10-30T10:00:00Z", end: "2026-10-30T10:01:00Z", exit: 2)
        failed.reported = Reported(status: .success, at: "2026-10-30T10:00:30Z")
        XCTAssertTrue(failed.failed)
        XCTAssertEqual(text(failed), "Failed with exit code 2 after 1 min 0 s")
        // While it runs, the run line says so.
        var running = makeRun("backup.5", .running, start: "2026-10-30T10:36:48Z")
        running.reported = Reported(status: .error, at: "2026-10-30T10:37:00Z")
        XCTAssertEqual(text(running), "Working for 3 min 12 s")
    }
}

final class CalendarLayoutTests: XCTestCase {
    /// A run early takes the place of the next time: the daemon's next run
    /// moves to the day after, but the schedule still has today's time.
    func testATimeThatAnEarlyRunTookIsNotPlanned() {
        let today = ApiDate.parse("2026-10-30T21:00:00Z")!
        let tomorrow = ApiDate.parse("2026-10-31T21:00:00Z")!
        let other = ApiDate.parse("2026-10-30T20:00:00Z")!
        let times = ["daily": [today, tomorrow], "hourly": [other], "done": [today]]
        let next = ["daily": tomorrow, "hourly": other]
        let left = PlannedTimes.from(times, next: next)
        XCTAssertEqual(left["daily"], [tomorrow], "21:00 today ran early")
        XCTAssertEqual(left["hourly"], [other])
        XCTAssertNil(left["done"], "a job with no next run has no planned time")
    }

    /// A random schedule has no list of times: the daemon chooses the next
    /// one when a run ends, so that one is all the calendar can show.
    func testARandomJobPlansOnlyTheTimeTheDaemonChose() {
        let chosen = ApiDate.parse("2026-10-30T14:37:00Z")!
        let daily = ApiDate.parse("2026-10-30T21:00:00Z")!
        let times: [String: [Date]] = ["posts": [], "running": [], "daily": [daily]]
        let left = PlannedTimes.from(times, next: ["posts": chosen, "daily": daily], random: ["posts", "running"])
        XCTAssertEqual(left["posts"], [chosen])
        XCTAssertNil(left["running"], "while its run runs, a random job has no next time")
        XCTAssertEqual(left["daily"], [daily])
    }

    func testTheMonthStartsOnMondayAndFillsWholeWeeks() {
        let days = MonthGrid.days(of: testNow, calendar: utcCalendar)
        XCTAssertEqual(days.count, 35)
        XCTAssertEqual(days.first?.number, 28, "Monday 28 September")
        XCTAssertTrue(days.first!.outside)
        XCTAssertEqual(days[3].number, 1, "1 October 2026 is a Thursday")
        XCTAssertFalse(days[3].outside)
        XCTAssertEqual(days.last?.number, 1, "Sunday 1 November")
        let marks = [TimeMark(id: "1", jobID: "a", mark: .succeeded, start: testNow),
                     TimeMark(id: "2", jobID: "a", mark: .failed, start: testNow),
                     TimeMark(id: "3", jobID: "a", mark: .planned, start: testNow)]
        XCTAssertEqual(MonthGrid.summary(marks), "2 runs, 1 failed, 1 planned")
        XCTAssertEqual(MonthGrid.counts(marks).map(\.mark), [.succeeded, .failed, .planned])
    }

    func testOverlappingBlocksShareTheColumnAndShortRunsGetAMinimumHeight() {
        let day = ApiDate.parse("2026-10-30T00:00:00Z")!
        func mark(_ start: String, _ end: String?) -> TimeMark {
            TimeMark(id: start, jobID: "a", mark: .succeeded, start: ApiDate.parse(start)!, end: end.flatMap(ApiDate.parse))
        }
        let blocks = WeekLayout.blocks([mark("2026-10-30T08:00:00Z", "2026-10-30T08:05:00Z"),
                                        mark("2026-10-30T08:20:00Z", "2026-10-30T09:00:00Z"),
                                        mark("2026-10-30T12:00:00Z", "2026-10-30T13:30:00Z")], day: day)
        XCTAssertEqual(blocks[0].top, 480)
        XCTAssertEqual(blocks[0].bottom, 520, "5 minutes, shown as 40")
        XCTAssertEqual(blocks[0].columns, 2)
        XCTAssertEqual(blocks[1].column, 1)
        XCTAssertEqual(blocks[2].columns, 1)
        XCTAssertEqual(blocks[2].bottom, 810)
    }
}

final class FrequentJobsTests: XCTestCase {
    private func marks(_ job: String, every minutes: Double, count: Int, mark: RunMark = .succeeded) -> [TimeMark] {
        (0..<count).map { i in
            TimeMark(id: "\(job).\(i)", jobID: job, mark: mark, start: testNow.addingTimeInterval(Double(i) * minutes * 60))
        }
    }

    func testHourlyJobsAreFrequentAndDailyJobsAreNot() {
        let all = marks("hourly", every: 60, count: 24) + marks("two-hours", every: 120, count: 6)
            + marks("four-hours", every: 240, count: 6) + marks("daily", every: 1440, count: 7)
        XCTAssertEqual(FrequentJobs.ids(all), ["hourly", "two-hours"])
    }

    func testOneExtraRunDoesNotMakeADailyJobFrequent() {
        var daily = marks("daily", every: 1440, count: 4)
        daily.append(TimeMark(id: "daily.now", jobID: "daily", mark: .succeeded, start: testNow.addingTimeInterval(600)))
        XCTAssertEqual(FrequentJobs.ids(daily), [])
    }

    func testFewRunsAreNotFrequent() {
        XCTAssertEqual(FrequentJobs.ids(marks("hourly", every: 60, count: 3)), [])
        XCTAssertEqual(FrequentJobs.ids(marks("hourly", every: 60, count: 4)), ["hourly"])
    }

    func testRunsAtTheSameMinuteCountOnce() {
        let same = (0..<5).map { TimeMark(id: "a.\($0)", jobID: "a", mark: .succeeded, start: testNow) }
        XCTAssertEqual(FrequentJobs.ids(same), [])
    }

    func testAFailedRunOfAFrequentJobStaysInTheGrid() {
        let hourly = marks("hourly", every: 60, count: 4)
        let failed = TimeMark(id: "hourly.x", jobID: "hourly", mark: .failed, start: testNow)
        let daily = TimeMark(id: "daily.1", jobID: "daily", mark: .planned, start: testNow)
        let split = FrequentJobs.split(hourly + [failed, daily], frequent: ["hourly"])
        XCTAssertEqual(split.grid.map(\.id), ["hourly.x", "daily.1"])
        XCTAssertEqual(split.ticks.count, 5)
    }
}

final class SchedulePresetTests: XCTestCase {
    func testEachButtonKeepsTheTimeOfDay() {
        let now = testNow
        XCTAssertEqual(SchedulePreset.everyDay.schedule(from: "30 8 * * mon-fri", now: now), "30 8 * * *")
        XCTAssertEqual(SchedulePreset.weekdays.schedule(from: "0 2 * * *", now: now), "0 2 * * mon-fri")
        XCTAssertEqual(SchedulePreset.everyWeek.schedule(from: "0 9 * * wed", now: now), "0 9 * * wed")
        XCTAssertEqual(SchedulePreset.everyWeek.schedule(from: "0 9 * * *", now: now), "0 9 * * mon")
        XCTAssertEqual(SchedulePreset.everyHour.schedule(from: "15 9 * * *", now: now), "15 * * * *")
        XCTAssertEqual(SchedulePreset.once.schedule(from: "0 9 * * *", now: now, calendar: utcCalendar), "@at 2026-10-31 09:00")
        XCTAssertEqual(SchedulePreset.in20Minutes.schedule(from: "", now: now), "@in 20m")
        XCTAssertEqual(SchedulePreset.everyDay.schedule(from: "*/30 * * * *", now: now), "0 9 * * *", "no fixed time: 09:00")
    }

    func testTheButtonOfASchedule() {
        XCTAssertEqual(SchedulePreset.matching("0 9 * * *"), .everyDay)
        XCTAssertEqual(SchedulePreset.matching("0 9 * * mon-fri"), .weekdays)
        XCTAssertEqual(SchedulePreset.matching("0 9 * * 3"), .everyWeek)
        XCTAssertEqual(SchedulePreset.matching("0 * * * *"), .everyHour)
        XCTAssertEqual(SchedulePreset.matching("@at 2026-11-05 09:00"), .once)
        XCTAssertNil(SchedulePreset.matching("0 8-18/2 * * mon-fri"))
        XCTAssertNil(SchedulePreset.matching("@daily"))
        XCTAssertEqual(SchedulePreset.matching("@always"), .always)
        XCTAssertEqual(SchedulePreset.always.schedule(from: "0 9 * * *"), "@always")
        XCTAssertEqual(SchedulePreset.matching("@random 4/day gap 3h"), .random)
        XCTAssertEqual(SchedulePreset.matching(" @RANDOM 1/day"), .random)
        XCTAssertEqual(SchedulePreset.random.schedule(from: "0 9 * * *"), "@random 1/day")
        XCTAssertEqual(SchedulePreset.random.schedule(from: "@random 4/day gap 3h"), "@random 4/day gap 3h", "the user's random schedule stays")
        XCTAssertTrue(Job.isRandom("@random 4/day gap 3h 09:00-21:00"))
        XCTAssertFalse(Job.isRandom("0 9 * * *"))
        XCTAssertFalse(Job.isRandom("@always"))
    }
}

final class MonitorDraftTests: XCTestCase {
    func testAMonitorKeepsItsRestartPolicyThroughTheEditor() throws {
        let restart = Restart(on: .failure, max: 5, delaySecs: 10, stopCodes: [2, 78])
        let saved = Job(id: "web", schedule: "@always", kind: .shell, command: "npm run dev", dir: "/tmp", restart: restart)
        var draft = JobDraft(job: saved)
        XCTAssertTrue(draft.isMonitor)
        XCTAssertEqual(draft.stopCodesText, "2, 78")
        XCTAssertEqual(try draft.job().get(), saved, "unchanged")

        draft.maxRestarts = 0
        draft.stopCodesText = "3 3,4"
        XCTAssertEqual(try draft.job().get().restart, Restart(on: .failure, max: nil, delaySecs: 10, stopCodes: [3, 4]))
        draft.stopCodesText = "two"
        guard case .failure = draft.job() else { return XCTFail("a stop code that is no number") }
    }

    func testDefaultsSendNoPolicyAndACronJobNever() throws {
        var draft = JobDraft(home: URL(fileURLWithPath: "/tmp"))
        draft.id = "web"
        draft.kind = .shell
        draft.command = "npm run dev"
        draft.schedule = "@always"
        XCTAssertNil(try draft.job().get().restart, "the defaults: the daemon's own")
        draft.maxRestarts = 3
        XCTAssertEqual(try draft.job().get().restart, Restart(max: 3))
        draft.schedule = "0 9 * * *"
        XCTAssertNil(try draft.job().get().restart, "restart is for @always only")
    }

    func testARestartRunSaysWhoStartedIt() {
        var run = try! Api.decoder.decode(Run.self, from: Data(#"{"id":"web.2","job_id":"web","trigger":"restart","status":"running","queued_at":"2026-11-29T10:00:00Z"}"#.utf8))
        XCTAssertEqual(RunText.chip(run), "Restarted")
        XCTAssertTrue(RunText.startedBy(run, scheduleText: nil).contains("monitor"))
        run.trigger = .schedule
        XCTAssertNil(RunText.chip(run))
    }
}

final class JobIconDraftTests: XCTestCase {
    private let flag = #"<svg viewBox="0 0 16 16"><path d="M0 0h9"/></svg>"#

    func testUseDefaultRemovesASavedIconAndANewJobSendsNone() throws {
        var saved = Job(id: "flag", schedule: "@daily", kind: .shell, command: "true", dir: "/tmp", icon: flag, iconColors: true)
        var draft = JobDraft(job: saved)
        XCTAssertEqual(try draft.job().get(), saved, "unchanged")
        draft.icon = ""
        let cleared = try draft.job().get()
        XCTAssertEqual(cleared.icon, "", "\"\" removes it; nil would keep it")
        XCTAssertFalse(cleared.iconColors, "no icon, no colors")

        saved.icon = nil
        saved.iconColors = false
        XCTAssertNil(try JobDraft(job: saved).job().get().icon, "it had none: none is sent")
        var new = JobDraft(home: URL(fileURLWithPath: "/tmp"))
        new.id = "x"
        new.prompt = "Do it"
        XCTAssertNil(try new.job().get().icon)
        new.icon = flag
        XCTAssertEqual(try new.job().get().icon, flag)
    }

}
