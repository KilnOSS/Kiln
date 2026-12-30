import Foundation

/// Small thread-safe counter so fetch closures can be captured by concurrent
/// tasks without tripping strict-concurrency checks.
final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0

    func increment() {
        lock.lock()
        defer { lock.unlock() }
        value += 1
    }

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

/// Captured only by a fetch closure, to prove a cached entry does not keep it.
final class Payload {}

@main struct InventoryTests {
    @MainActor static func main() async {
        do {
            let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
            defer { try? FileManager.default.removeItem(at: folder) }
            precondition(ComposeProject.resolve(folder) == nil)
            let legacy = folder.appendingPathComponent("docker-compose.yml")
            let preferred = folder.appendingPathComponent("compose.yaml")
            try Data().write(to: legacy)
            precondition(ComposeProject.resolve(folder)?.path == legacy.path)
            try Data().write(to: preferred)
            precondition(ComposeProject.resolve(folder)?.path == preferred.path)
            precondition(ComposeProject.resolve(legacy)?.path == legacy.path)
            precondition(ComposeProject.resolve(URL(string: "https://example.org/compose.yaml")!) == nil)
        } catch { fatalError("Compose discovery fixture failed: \(error)") }
        let cache = Inventory()
        let calls = Counter()
        @Sendable func load(_ provider: Runtime, _ resource: Resource) async -> Reply {
            await cache.load(provider, resource) {
                calls.increment()
                await Task.yield()
                return Reply(items: [])
            }
        }
        async let first = load(.apple, .containers)
        async let second = load(.apple, .containers)
        _ = await (first, second)
        precondition(calls.count == 1)
        _ = await load(.docker, .containers)
        cache.invalidate(.apple)
        _ = await load(.docker, .containers)
        precondition(calls.count == 2)
        let expired = Inventory(lifetime: .zero)
        for _ in 0..<2 {
            _ = await expired.load(.apple, .images) { calls.increment(); return Reply(items: []) }
            _ = await cache.load(.apple, .images) { calls.increment(); return Reply(error: "offline") }
        }
        precondition(calls.count == 6)

        // A fetch that outlives a tiny timeout returns a clear error promptly.
        let timed = Counter()
        let start = ContinuousClock.now
        let timeoutReply = await Reply.withTimeout(.milliseconds(50)) {
            timed.increment()
            try? await Task.sleep(for: .seconds(5))
            return Reply(items: [])
        }
        precondition(timed.count == 1)
        precondition(timeoutReply.items == nil)
        precondition(timeoutReply.error != nil, "timeout should surface an error")
        precondition(start.duration(to: .now) < .seconds(2), "timeout should not wait for the fetch")

        // Cancellation must win even when a cached reply is ready.
        let warm = Inventory()
        _ = await warm.load(.apple, .images) { Reply(items: []) }
        let beforeCancellation = warm.metrics
        let cancelledHit = await Task { @MainActor in
            withUnsafeCurrentTask { $0?.cancel() }
            return await warm.load(.apple, .images) { preconditionFailure("unexpected fetch") }
        }.value
        precondition(cancelledHit.error == Reply.cancelledMessage)
        precondition(warm.metrics == beforeCancellation)

        // Start synchronously through waiter registration, then invalidate
        // before the queued main-actor fetch can run.
        let queued = Inventory()
        let queuedCalls = Counter()
        let stale = Task.immediate { @MainActor in
            await queued.load(.apple, .images) {
                queuedCalls.increment()
                return Reply(items: [])
            }
        }
        precondition(queued.metrics.requests == 1)
        queued.invalidate(.apple)
        let staleReply = await stale.value
        precondition(staleReply.error == Reply.cancelledMessage)
        _ = await queued.load(.apple, .images) { Reply(items: []) }
        precondition(queuedCalls.count == 0, "invalidated fetch should never start")
        precondition(queued.metrics.cacheSize == 1)

        // A cancelled caller must not leave a stuck entry for later lookups.
        let cancellable = Inventory()
        let cancelledCalls = Counter()
        let pending = Task {
            await cancellable.load(.apple, .volumes) {
                cancelledCalls.increment()
                try? await Task.sleep(for: .milliseconds(100))
                return Reply(items: [])
            }
        }
        try? await Task.sleep(for: .milliseconds(10))
        pending.cancel()
        _ = await pending.value
        _ = await cancellable.load(.apple, .volumes) {
            cancelledCalls.increment()
            return Reply(items: [])
        }
        precondition(cancelledCalls.count == 2, "cancelled entry should not be reused")

        // Metrics distinguish a coalesced wait from a warm cache hit, and a
        // successful reply is served from the cache without another fetch.
        let metricsCache = Inventory()
        let metricsCalls = Counter()
        @Sendable func metricsLoad() async -> Reply {
            await metricsCache.load(.apple, .containers) {
                metricsCalls.increment()
                await Task.yield()
                return Reply(items: [])
            }
        }
        async let metricsFirst = metricsLoad()
        async let metricsSecond = metricsLoad()
        _ = await (metricsFirst, metricsSecond)
        precondition(metricsCalls.count == 1)
        var metrics = metricsCache.metrics
        precondition(metrics.requests == 1)
        precondition(metrics.coalescedWaits == 1)
        precondition(metrics.cacheHits == 0)
        _ = await metricsLoad()
        metrics = metricsCache.metrics
        precondition(metricsCalls.count == 1, "warm hits must not fetch again")
        precondition(metrics.cacheHits == 1)
        precondition(metrics.failures == 0)

        // The cache lifetime is configurable; zero expires immediately while a
        // long lifetime keeps serving the same reply.
        let expiryCache = Inventory(lifetime: .zero)
        let expiryCalls = Counter()
        for _ in 0..<2 {
            _ = await expiryCache.load(.apple, .images) {
                expiryCalls.increment()
                return Reply(items: [])
            }
        }
        precondition(expiryCalls.count == 2, "zero lifetime should not cache")
        precondition(expiryCache.metrics.requests == 2)
        precondition(expiryCache.metrics.cacheHits == 0)

        let longCache = Inventory(lifetime: .seconds(60))
        let longCalls = Counter()
        for _ in 0..<2 {
            _ = await longCache.load(.apple, .images) {
                longCalls.increment()
                return Reply(items: [])
            }
        }
        precondition(longCalls.count == 1, "long lifetime should cache")

        // The tuned default lifetime serves warm entries, and an explicit
        // invalidate (Refresh, runtime switch or mutation) bypasses them.
        precondition(Inventory.defaultLifetime == .seconds(45))
        let tuned = Inventory()
        let tunedCalls = Counter()
        for _ in 0..<2 {
            _ = await tuned.load(.apple, .containers) {
                tunedCalls.increment()
                return Reply(items: [])
            }
        }
        precondition(tunedCalls.count == 1, "default lifetime should cache")
        tuned.invalidate(.apple)
        _ = await tuned.load(.apple, .containers) {
            tunedCalls.increment()
            return Reply(items: [])
        }
        precondition(tunedCalls.count == 2, "invalidate must bypass a warm entry")
        precondition(tuned.metrics.cacheHits == 1)
        // Another runtime is a separate key and is never served from it.
        _ = await tuned.load(.docker, .containers) {
            tunedCalls.increment()
            return Reply(items: [])
        }
        precondition(tunedCalls.count == 3, "runtimes must not share cache entries")

        // The entry cap evicts the least recently used completed key. A hit
        // refreshes recency, so the untouched key goes first.
        let bounded = Inventory(lifetime: .seconds(60), capacity: 2)
        let boundedCalls = Counter()
        @Sendable func boundedLoad(_ resource: Resource) async -> Reply {
            await bounded.load(.apple, resource) {
                boundedCalls.increment()
                return Reply(items: [])
            }
        }
        _ = await boundedLoad(.containers)
        _ = await boundedLoad(.images)
        _ = await boundedLoad(.containers) // hit: images is now least recent
        precondition(bounded.metrics.cacheHits == 1)
        _ = await boundedLoad(.volumes) // evicts images
        var boundedMetrics = bounded.metrics
        precondition(boundedMetrics.cacheSize == 2)
        precondition(boundedMetrics.evictions == 1)
        _ = await boundedLoad(.images) // evicted, so it fetches again
        precondition(boundedCalls.count == 4)
        _ = await boundedLoad(.volumes) // still cached
        _ = await boundedLoad(.images) // still cached
        precondition(boundedCalls.count == 4)
        boundedMetrics = bounded.metrics
        precondition(boundedMetrics.cacheHits == 3)

        // Expired entries are swept on the next load instead of surviving
        // until the same key is requested again.
        let sweeping = Inventory(lifetime: .zero)
        let sweepCalls = Counter()
        _ = await sweeping.load(.apple, .containers) {
            sweepCalls.increment()
            return Reply(items: [])
        }
        precondition(sweeping.metrics.cacheSize == 0, "zero lifetime must not retain")
        _ = await sweeping.load(.apple, .images) {
            sweepCalls.increment()
            return Reply(items: [])
        }
        precondition(sweeping.metrics.cacheSize == 0)
        precondition(sweepCalls.count == 2)
        let shortLived = Inventory(lifetime: .milliseconds(1))
        _ = await shortLived.load(.apple, .networks) { Reply(items: []) }
        precondition(shortLived.metrics.cacheSize == 1)
        try? await Task.sleep(for: .milliseconds(20))
        _ = await shortLived.load(.docker, .networks) { Reply(items: []) }
        precondition(shortLived.metrics.cacheSize == 1, "expired entry should be swept")

        // Invalidation drops cached entries so the next lookup fetches again.
        let invalidationCache = Inventory()
        let invalidationCalls = Counter()
        for _ in 0..<2 {
            _ = await invalidationCache.load(.apple, .volumes) {
                invalidationCalls.increment()
                return Reply(items: [])
            }
        }
        precondition(invalidationCalls.count == 1)
        invalidationCache.invalidate(.apple)
        _ = await invalidationCache.load(.apple, .volumes) {
            invalidationCalls.increment()
            return Reply(items: [])
        }
        precondition(invalidationCalls.count == 2)
        precondition(invalidationCache.metrics.requests == 2)
        precondition(invalidationCache.metrics.cacheHits == 1)

        // A timed-out fetch is recorded as both a timeout and a failure, and
        // is not cached.
        let timeoutCache = Inventory()
        let timeoutCalls = Counter()
        let timeoutResult = await timeoutCache.load(.apple, .networks) {
            timeoutCalls.increment()
            return await Reply.withTimeout(.milliseconds(50)) {
                try? await Task.sleep(for: .seconds(5))
                return Reply(items: [])
            }
        }
        precondition(timeoutCalls.count == 1)
        precondition(timeoutResult.isTimeout)
        let timeoutMetrics = timeoutCache.metrics
        precondition(timeoutMetrics.requests == 1)
        precondition(timeoutMetrics.timeouts == 1)
        precondition(timeoutMetrics.failures == 1)
        _ = await timeoutCache.load(.apple, .networks) {
            timeoutCalls.increment()
            return Reply(items: [])
        }
        precondition(timeoutCalls.count == 2, "timed-out entries must not be cached")

        // Ordinary errors count as failures, not timeouts.
        let failureCache = Inventory()
        _ = await failureCache.load(.docker, .images) { Reply(error: "offline") }
        let failureMetrics = failureCache.metrics
        precondition(failureMetrics.failures == 1)
        precondition(failureMetrics.timeouts == 0)
        precondition(failureMetrics.cacheSize == 0, "failed entries must not be retained")

        // One cancelled waiter must not kill work another caller is awaiting.
        let shared = Inventory()
        let sharedCalls = Counter()
        let sharedCancelled = Counter()
        let firstWaiter = Task {
            await shared.load(.apple, .containers) {
                sharedCalls.increment()
                do { try await Task.sleep(for: .milliseconds(200)) }
                catch { sharedCancelled.increment(); return Reply(error: Reply.cancelledMessage) }
                return Reply(items: [])
            }
        }
        try? await Task.sleep(for: .milliseconds(20))
        let secondWaiter = Task {
            await shared.load(.apple, .containers) {
                sharedCalls.increment()
                return Reply(items: [])
            }
        }
        try? await Task.sleep(for: .milliseconds(20))
        firstWaiter.cancel()
        _ = await firstWaiter.value
        let secondReply = await secondWaiter.value
        precondition(sharedCalls.count == 1, "shared fetch should run once")
        precondition(sharedCancelled.count == 0, "one cancelled waiter must not cancel shared work")
        precondition(secondReply.items != nil, "remaining waiter should get the result")
        precondition(shared.metrics.coalescedWaits == 1, "second caller should be counted as a waiter")
        precondition(shared.metrics.cacheSize == 1, "completed shared entry should be cached")

        // When every waiter is gone the shared entry is cancelled and removed.
        let abandoned = Inventory()
        let abandonedCalls = Counter()
        let abandonedCancelled = Counter()
        let abandonedStart = ContinuousClock.now
        let firstAbandon = Task {
            await abandoned.load(.apple, .images) {
                abandonedCalls.increment()
                do { try await Task.sleep(for: .seconds(5)) }
                catch { abandonedCancelled.increment(); return Reply(error: Reply.cancelledMessage) }
                return Reply(items: [])
            }
        }
        try? await Task.sleep(for: .milliseconds(20))
        let secondAbandon = Task {
            await abandoned.load(.apple, .images) {
                abandonedCalls.increment()
                return Reply(items: [])
            }
        }
        try? await Task.sleep(for: .milliseconds(20))
        firstAbandon.cancel()
        secondAbandon.cancel()
        _ = await firstAbandon.value
        _ = await secondAbandon.value
        precondition(abandonedCalls.count == 1, "coalesced waiters must share one fetch")
        precondition(abandonedCancelled.count == 1, "last waiter leaving should cancel the fetch")
        precondition(abandonedStart.duration(to: .now) < .seconds(2),
                     "cancelled shared work should return promptly")
        precondition(abandoned.metrics.cacheSize == 0, "abandoned entry should be removed")
        _ = await abandoned.load(.apple, .images) {
            abandonedCalls.increment()
            return Reply(items: [])
        }
        precondition(abandonedCalls.count == 2, "cancelled entry must not be reused")

        // A cancelled caller returns promptly even when the fetch ignores
        // cancellation: the waiter is released synchronously, not via a hop.
        let prompt = Inventory()
        let promptStarted = Counter()
        let promptCaller = Task {
            await prompt.load(.apple, .containers) {
                promptStarted.increment()
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    DispatchQueue.global().asyncAfter(deadline: .now() + 0.3) {
                        continuation.resume()
                    }
                }
                return Reply(items: [])
            }
        }
        while promptStarted.count == 0 { await Task.yield() }
        let promptStart = ContinuousClock.now
        promptCaller.cancel()
        _ = await promptCaller.value
        precondition(promptStart.duration(to: .now) < .milliseconds(100),
                     "cancellation must not await uncooperative work")

        // A load right after that cancellation starts fresh work instead of
        // joining the flight that is being abandoned.
        let notJoined = Inventory()
        let notJoinedCalls = Counter()
        let firstNotJoined = Task {
            await notJoined.load(.apple, .images) {
                notJoinedCalls.increment()
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) {
                        continuation.resume()
                    }
                }
                return Reply(items: [])
            }
        }
        while notJoinedCalls.count == 0 { await Task.yield() }
        firstNotJoined.cancel()
        _ = await notJoined.load(.apple, .images) {
            notJoinedCalls.increment()
            return Reply(items: [])
        }
        precondition(notJoinedCalls.count == 2, "must not coalesce onto work being abandoned")
        _ = await firstNotJoined.value

        // Invalidation releases in-flight waiters instead of leaving them
        // blocked on work that was cancelled.
        let invalidating = Inventory()
        let invalidatingStarted = Counter()
        let invalidatingCaller = Task {
            await invalidating.load(.apple, .volumes) {
                invalidatingStarted.increment()
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) {
                        continuation.resume()
                    }
                }
                return Reply(items: [])
            }
        }
        while invalidatingStarted.count == 0 { await Task.yield() }
        invalidating.invalidate(.apple)
        let invalidatedReply = await invalidatingCaller.value
        precondition(invalidatedReply.items == nil, "invalidated waiter should be released")

        // Capacity is enforced when flights settle, not only when inserting.
        let settledCap = Inventory(lifetime: .seconds(60), capacity: 1)
        async let cappedFirst: Reply = settledCap.load(.apple, .containers) {
            try? await Task.sleep(for: .milliseconds(50))
            return Reply(items: [])
        }
        async let cappedSecond: Reply = settledCap.load(.apple, .images) {
            try? await Task.sleep(for: .milliseconds(50))
            return Reply(items: [])
        }
        _ = await (cappedFirst, cappedSecond)
        precondition(settledCap.metrics.cacheSize <= 1,
                     "cap must hold once flights settle")

        // Expired entries are not reported by metrics even before a sweep.
        let expiredMetrics = Inventory(lifetime: .milliseconds(1))
        _ = await expiredMetrics.load(.apple, .networks) { Reply(items: []) }
        try? await Task.sleep(for: .milliseconds(20))
        precondition(expiredMetrics.metrics.cacheSize == 0,
                     "expired entries must not be reported")

        // A cached entry must not retain the fetch closure's captured context.
        let retention = Inventory(lifetime: .seconds(60))
        weak var weakPayload: Payload?
        do {
            let payload = Payload()
            weakPayload = payload
            _ = await retention.load(.apple, .containers) {
                _ = payload
                return Reply(items: [])
            }
        }
        await Task.yield()
        precondition(weakPayload == nil,
                     "a cached entry must not retain the fetch context")

        // Stress: many concurrent callers over the same and different keys.
        // Each key fetches once, the cache stays under its cap, and every
        // caller lands in exactly one counter bucket.
        let stress = Inventory(lifetime: .seconds(60), capacity: 32)
        let stressCalls = Counter()
        let stressKeys = Runtime.allCases.flatMap { runtime in
            Resource.allCases.map { (runtime, $0) }
        }
        let stressCallers = 160
        @Sendable func stressLoad(_ runtime: Runtime, _ resource: Resource) async -> Reply {
            await stress.load(runtime, resource) {
                stressCalls.increment()
                try? await Task.sleep(for: .milliseconds(10))
                return Reply(items: [])
            }
        }
        await withTaskGroup(of: Void.self) { group in
            for index in 0..<stressCallers {
                group.addTask {
                    let (runtime, resource) = stressKeys[index % stressKeys.count]
                    _ = await stressLoad(runtime, resource)
                }
            }
        }
        precondition(stressCalls.count == stressKeys.count,
                     "concurrent callers must share one fetch per key")
        let stressMetrics = stress.metrics
        precondition(stressMetrics.requests == stressKeys.count)
        precondition(stressMetrics.cacheSize == stressKeys.count, "cache must stay bounded")
        precondition(stressMetrics.evictions == 0)
        precondition(stressMetrics.failures == 0)
        precondition(stressMetrics.requests + stressMetrics.coalescedWaits + stressMetrics.cacheHits
                     == stressCallers, "every caller must be counted exactly once")

        // Expired stress entries are swept on the next load, not retained.
        let expiring = Inventory(lifetime: .milliseconds(1), capacity: 32)
        let expiringCalls = Counter()
        @Sendable func expiringLoad(_ runtime: Runtime, _ resource: Resource) async -> Reply {
            await expiring.load(runtime, resource) {
                expiringCalls.increment()
                return Reply(items: [])
            }
        }
        await withTaskGroup(of: Void.self) { group in
            for index in 0..<32 {
                group.addTask {
                    _ = await expiringLoad(.apple, Resource.allCases[index % Resource.allCases.count])
                }
            }
        }
        try? await Task.sleep(for: .milliseconds(20))
        _ = await expiringLoad(.docker, .containers)
        precondition(expiring.metrics.cacheSize == 1, "expired entries must not be retained")
        precondition(expiring.metrics.evictions == 0)

        // Per-action budgets: short by default, long when a call opts in, and
        // a long budget still lets a quick operation finish.
        precondition(Reply.listingTimeout == .seconds(30))
        precondition(Reply.actionTimeout == .seconds(600))
        let quick = await Reply.withTimeout(Reply.actionTimeout) { Reply(items: []) }
        precondition(quick.items != nil)

        // Decoded output is retained only up to the cap, keeping its tail.
        let longText = String(repeating: "a", count: Reply.outputLimit) + "TAIL"
        let longJSON = Data(#"{"output":"\#(longText)","items":[]}"#.utf8)
        do {
            let capped = try JSONDecoder().decode(Reply.self, from: longJSON)
            precondition(capped.output?.count == Reply.outputLimit)
            precondition(capped.output?.hasSuffix("TAIL") == true)
            precondition(capped.items?.isEmpty == true)
        } catch {
            preconditionFailure("capped reply should decode: \(error)")
        }
        let shortJSON = Data(#"{"output":"short","items":[]}"#.utf8)
        let shortReply = try? JSONDecoder().decode(Reply.self, from: shortJSON)
        precondition(shortReply?.output == "short")
        precondition(shortReply?.items?.isEmpty == true)

        // The tail is capped in bytes and never starts mid-scalar, so a
        // multi-byte character is not replaced with U+FFFD.
        let multibyte = String(repeating: "é", count: Reply.outputLimit)
        let multibyteJSON = Data(#"{"output":"\#(multibyte)","items":[]}"#.utf8)
        do {
            let capped = try JSONDecoder().decode(Reply.self, from: multibyteJSON)
            precondition(capped.output?.utf8.count == Reply.outputLimit)
            precondition(capped.output?.contains("\u{FFFD}") == false,
                         "the tail must begin on a scalar boundary")
        } catch {
            preconditionFailure("multibyte reply should decode: \(error)")
        }

        // `disk json` rows reuse Item: the storage fields are optional, and
        // source/state/detail default to empty instead of failing the decode.
        let diskJSON = Data(#"""
        {"items":[
          {"key":"images","name":"Images","total":3,"active":1,"size":40,"reclaimable":30,"sizeText":"40 B","reclaimableText":"30 B"},
          {"key":"containers","name":"Containers","total":2,"active":0,"size":20,"reclaimable":10,"sizeText":"20 B","reclaimableText":"10 B"}
        ],"output":"Images: 40 B used · 30 B reclaimable"}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: diskJSON)
            precondition(reply.items?.count == 2)
            let images = reply.items?.first
            precondition(images?.key == "images")
            precondition(images?.name == "Images")
            precondition(images?.total == 3)
            precondition(images?.active == 1)
            precondition(images?.size == 40)
            precondition(images?.reclaimable == 30)
            precondition(images?.sizeText == "40 B")
            precondition(images?.reclaimableText == "30 B")
            precondition(images?.source == "")
            precondition(images?.state == "")
            precondition(images?.detail == "")
            precondition(reply.output == "Images: 40 B used · 30 B reclaimable")
        } catch {
            preconditionFailure("disk rows should decode: \(error)")
        }

        // Ordinary container rows keep decoding and leave storage fields nil.
        let containerJSON = Data(
            #"{"items":[{"key":"abc","name":"web","source":"nginx","state":"running","detail":"8080:80"}]}"#.utf8)
        let containerReply = try? JSONDecoder().decode(Reply.self, from: containerJSON)
        precondition(containerReply?.items?.first?.state == "running")
        precondition(containerReply?.items?.first?.source == "nginx")
        precondition(containerReply?.items?.first?.total == nil)
        precondition(containerReply?.items?.first?.sizeText == nil)
        precondition(containerReply?.items?.first?.project == nil)

        // A Compose-labelled row decodes its optional project; rows from an
        // engine that does not label them keep decoding with nil.
        let composeRowJSON = Data(
            #"{"items":[{"key":"abc","name":"supabase-db-1","project":"supabase","state":"running"}]}"#.utf8)
        let composeRowReply = try? JSONDecoder().decode(Reply.self, from: composeRowJSON)
        precondition(composeRowReply?.items?.first?.project == "supabase")

        // Kubernetes rows carry one optional nested `k8s` object. A pod fills
        // readiness, restarts, node, age, image and ports; unrelated fields
        // stay nil instead of being guessed.
        let podK8sJSON = Data(#"""
        {"items":[{"key":"kiln-docker/default/pod/nginx-abc","name":"nginx-abc",
          "source":"nginx:1.27","state":"Running",
          "detail":"Ready 1/1 · 0 restarts · kiln-docker · 3d",
          "limits":"cpu=100m mem=128Mi","localPorts":[],
          "k8s":{"kind":"pod","context":"kiln-docker","namespace":"default",
                 "phase":"running","ready":"1/1","restarts":2,"node":"kiln-docker",
                 "age":"3d","ageSeconds":259200,"image":"nginx:1.27",
                 "ports":["80/TCP"]}}]}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: podK8sJSON)
            let meta = reply.items?.first?.k8s
            precondition(meta?.kind == "pod")
            precondition(meta?.context == "kiln-docker")
            precondition(meta?.namespace == "default")
            precondition(meta?.phase == "running")
            precondition(meta?.ready == "1/1")
            precondition(meta?.restarts == 2)
            precondition(meta?.node == "kiln-docker")
            precondition(meta?.age == "3d")
            precondition(meta?.ageSeconds == 259200)
            precondition(meta?.image == "nginx:1.27")
            precondition(meta?.ports == ["80/TCP"])
            precondition(meta?.clusterIP == nil)
            precondition(meta?.localPort == nil)
        } catch {
            preconditionFailure("Kubernetes pod rows should decode: \(error)")
        }

        // A service adds the cluster IP, selector and service ports.
        let serviceK8sJSON = Data(#"""
        {"items":[{"key":"kiln-docker/default/service/nginx","name":"nginx",
          "source":"ClusterIP","state":"Active","detail":"ClusterIP 10.43.0.10 · 80/TCP",
          "limits":"","localPorts":[],
          "k8s":{"kind":"service","context":"kiln-docker","namespace":"default",
                 "phase":"active","clusterIP":"10.43.0.10","ports":["80/TCP → 8080"],
                 "selector":"app=nginx","age":"3d","ageSeconds":259200}}]}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: serviceK8sJSON)
            let meta = reply.items?.first?.k8s
            precondition(meta?.kind == "service")
            precondition(meta?.clusterIP == "10.43.0.10")
            precondition(meta?.ports == ["80/TCP → 8080"])
            precondition(meta?.selector == "app=nginx")
            precondition(meta?.restarts == nil)
        } catch {
            preconditionFailure("Kubernetes service rows should decode: \(error)")
        }

        // A forward carries the loopback and remote ports plus liveness.
        let forwardK8sJSON = Data(#"""
        {"items":[{"key":"forward/127.0.0.1:18080","name":"18080",
          "source":"10.43.0.10:80","state":"Active",
          "detail":"127.0.0.1:18080 → 10.43.0.10:80 · pid 4242","localPorts":[18080],
          "k8s":{"kind":"forward","context":"kiln-docker","phase":"active",
                 "localPort":18080,"remotePort":80,"target":"10.43.0.10","healthy":true}}]}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: forwardK8sJSON)
            let item = reply.items?.first
            let meta = item?.k8s
            precondition(item?.localPorts == [18080])
            precondition(meta?.kind == "forward")
            precondition(meta?.localPort == 18080)
            precondition(meta?.remotePort == 80)
            precondition(meta?.target == "10.43.0.10")
            precondition(meta?.healthy == true)
        } catch {
            preconditionFailure("Kubernetes forward rows should decode: \(error)")
        }

        // A status row adds the tunnel/kubeconfig booleans and the k3s version.
        let statusK8sJSON = Data(#"""
        {"items":[{"key":"kiln-docker/cluster","name":"Kiln Docker VM",
          "source":"k3s v1.37.4+k3s1","state":"Running",
          "detail":"Node Ready · k3s 120 MiB RSS · API 127.0.0.1:6445","limits":"",
          "localPorts":[],
          "k8s":{"kind":"status","context":"kiln-docker","phase":"running",
                 "healthy":true,"tunnel":true,"kubeconfig":true,
                 "version":"v1.37.4+k3s1","boot":false}}]}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: statusK8sJSON)
            let meta = reply.items?.first?.k8s
            precondition(meta?.kind == "status")
            precondition(meta?.phase == "running")
            precondition(meta?.healthy == true)
            precondition(meta?.tunnel == true)
            precondition(meta?.kubeconfig == true)
            precondition(meta?.version == "v1.37.4+k3s1")
            precondition(meta?.boot == false)
        } catch {
            preconditionFailure("Kubernetes status rows should decode: \(error)")
        }

        // Every `k8s` field is optional, and a row without the object still
        // decodes to nil.
        let minimalK8sJSON = Data(
            #"{"items":[{"key":"k","name":"n","k8s":{"kind":"service"}}]}"#.utf8)
        let minimalK8s = try? JSONDecoder().decode(Reply.self, from: minimalK8sJSON)
        precondition(minimalK8s?.items?.first?.k8s?.kind == "service")
        precondition(minimalK8s?.items?.first?.k8s?.phase == nil)
        precondition(containerReply?.items?.first?.k8s == nil)

        // A machine row carries one nested machine object. Inventory fields
        // decode, and a row without `machine` keeps decoding as before.
        precondition(Resource.machines.symbol == "desktopcomputer")
        precondition(Resource.machines.source == "Distro / State")
        let machineJSON = Data(#"""
        {"items":[{
          "key":"dev","name":"dev","source":"Ubuntu 24.04","state":"running",
          "detail":"ubuntu@127.0.0.1:55230","limits":"2 CPU · 2 GB · 3.8/32 GB",
          "machine":{
            "backend":"qemu","distro":"ubuntu","version":"24.04","arch":"arm64",
            "cpus":2,"memoryMiB":2048,"diskVirtualGiB":32,"diskUsedGiB":3.8,
            "sshUser":"ubuntu","sshHost":"127.0.0.1","sshPort":55230,
            "sshAvailable":true,"shellAvailable":true,"isolated":true,
            "homeMount":"none","createdAt":"2026-12-23T10:00:00Z",
            "configPath":"/Users/me/.kiln/machines/dev/machine.json"
          }
        }]}
        """#.utf8)
        do {
            let reply = try JSONDecoder().decode(Reply.self, from: machineJSON)
            let item = reply.items?.first
            precondition(item?.key == "dev")
            precondition(item?.source == "Ubuntu 24.04")
            precondition(item?.state == "running")
            precondition(item?.detail == "ubuntu@127.0.0.1:55230")
            precondition(item?.limits == "2 CPU · 2 GB · 3.8/32 GB")
            let machine = item?.machine
            precondition(machine?.backend == "qemu")
            precondition(machine?.distro == "ubuntu")
            precondition(machine?.version == "24.04")
            precondition(machine?.arch == "arm64")
            precondition(machine?.cpus == 2)
            precondition(machine?.memoryMiB == 2048)
            precondition(machine?.diskVirtualGiB == 32)
            precondition(machine?.diskUsedGiB == 3.8)
            precondition(machine?.sshUser == "ubuntu")
            precondition(machine?.sshHost == "127.0.0.1")
            precondition(machine?.sshPort == 55230)
            precondition(machine?.sshAvailable == true)
            precondition(machine?.isolated == true)
            precondition(machine?.configPath == "/Users/me/.kiln/machines/dev/machine.json")
            // Catalog-only fields are nil on an inventory row.
            precondition(machine?.tier == nil)
            precondition(machine?.backends == nil)
            precondition(machine?.isDefault == nil)
        } catch {
            preconditionFailure("machine rows should decode: \(error)")
        }

        // A failed disk query is null, not a guessed size, and an ordinary row
        // without the nested object still decodes to nil.
        let machineNullDiskJSON = Data(#"""
        {"items":[{"key":"build","name":"build","state":"stopped",
          "machine":{"cpus":1,"memoryMiB":1024,"diskVirtualGiB":16,
                     "diskUsedGiB":null}}]}
        """#.utf8)
        let nullDiskReply = try? JSONDecoder().decode(Reply.self, from: machineNullDiskJSON)
        precondition(nullDiskReply?.items?.first?.machine?.diskUsedGiB == nil)
        precondition(nullDiskReply?.items?.first?.machine?.diskVirtualGiB == 16)
        precondition(nullDiskReply?.items?.first?.machine?.sshPort == nil)

        // Catalog rows reuse the same shape: inventory fields are absent and
        // the catalog fields decode, including the `default` key.
        let catalogJSON = Data(#"""
        {"items":[{"key":"ubuntu:24.04","name":"Ubuntu","source":"24.04 LTS",
          "state":"tier-1","detail":"arm64 · ~577 MB download",
          "machine":{"distro":"ubuntu","version":"24.04","arch":"arm64",
                     "tier":1,"backends":["qemu"],"downloadMiB":577,"default":true}}]}
        """#.utf8)
        let catalogReply = try? JSONDecoder().decode(Reply.self, from: catalogJSON)
        precondition(catalogReply?.items?.first?.machine?.tier == 1)
        precondition(catalogReply?.items?.first?.machine?.backends == ["qemu"])
        precondition(catalogReply?.items?.first?.machine?.downloadMiB == 577)
        precondition(catalogReply?.items?.first?.machine?.isDefault == true)

        // Recent Compose projects round-trip through Application Support JSON,
        // stay most-recent-first without duplicates, are bounded, and a corrupt
        // file degrades to an empty list instead of crashing.
        let temporary = FileManager.default.temporaryDirectory
            .appending(path: "kiln-compose-tests-\(UUID().uuidString)")
        let storeURL = temporary.appending(path: "compose-projects.json")
        defer { try? FileManager.default.removeItem(at: temporary) }
        let alpha = ComposeProject(
            file: "/tmp/a/compose.yaml", name: "alpha",
            addedAt: Date(timeIntervalSince1970: 1)
        )
        let beta = ComposeProject(
            file: "/tmp/b/compose.yaml", name: "beta",
            addedAt: Date(timeIntervalSince1970: 2)
        )
        var saved = ComposeProjectStore.adding(alpha, to: [])
        saved = ComposeProjectStore.adding(beta, to: saved)
        precondition(saved.map(\.name) == ["beta", "alpha"])
        saved = ComposeProjectStore.adding(alpha, to: saved)
        precondition(saved.map(\.name) == ["alpha", "beta"], "re-adding must not duplicate")
        try? ComposeProjectStore.save(saved, to: storeURL)
        let loaded = ComposeProjectStore.load(from: storeURL)
        precondition(loaded.map(\.id) == saved.map(\.id))
        precondition(loaded.first?.addedAt == saved.first?.addedAt)
        let remaining = ComposeProjectStore.removing(alpha.id, from: loaded)
        precondition(remaining.map(\.name) == ["beta"])
        try? Data("not json".utf8).write(to: storeURL)
        precondition(ComposeProjectStore.load(from: storeURL).isEmpty)
        let many = (0..<(ComposeProjectStore.limit + 5)).map {
            ComposeProject(file: "/tmp/\($0)/compose.yaml", name: "p\($0)")
        }
        try? ComposeProjectStore.save(many, to: storeURL)
        precondition(ComposeProjectStore.load(from: storeURL).count == ComposeProjectStore.limit)

        // A suggested project name is always legal for the engine.
        precondition(ComposeProject.suggestedName(forFile: "/tmp/My Project/compose.yaml") == "my-project")
        precondition(ComposeProject.suggestedName(forFile: "/tmp/---/compose.yaml") == "compose")
        precondition(ComposeProject.suggestedName(forFile: "/tmp/9 Lives/compose.yaml") == "9-lives")

        // Provider status is classified from the last reply only: no probe,
        // no polling, and a stopped VM is separated from an SSH failure by the
        // engine's own wording.
        precondition(ProviderStatus(runtime: .docker, reply: nil) == .checking)
        precondition(ProviderStatus(runtime: .docker, reply: Reply(items: [])) == .connected)
        precondition(ProviderStatus(runtime: .docker, reply: Reply(error: "Start the Docker VM first")) == .vmStopped)
        precondition(ProviderStatus(runtime: .docker, reply: Reply(error: "QMP is unavailable")) == .vmStopped)
        precondition(
            ProviderStatus(runtime: .docker,
                           reply: Reply(error: "ssh: connect to host 127.0.0.1 port 55229: Connection refused"))
                == .sshRefused)
        precondition(ProviderStatus(runtime: .docker, reply: Reply(error: "Permission denied (publickey).")) == .sshRefused)
        precondition(ProviderStatus(runtime: .apple, reply: Reply(error: "container: command not found")) == .failed)
        precondition(ProviderStatus(runtime: .apple, reply: Reply(error: "Start the Docker VM first")) == .failed)

        // Host parsing for the loopback domain proxy: only
        // <container>.kiln.local with one optional numeric port is routed.
        precondition(DomainHost.parse("web.kiln.local") == DomainHost(label: "web", port: nil))
        precondition(DomainHost.parse("Web.Kiln.Local.") == DomainHost(label: "web", port: nil))
        precondition(DomainHost.parse("  web.kiln.local  ") == DomainHost(label: "web", port: nil))
        precondition(DomainHost.parse("web.kiln.local:18080") == DomainHost(label: "web", port: 18080))
        precondition(DomainHost.parse("my.web.kiln.local") == DomainHost(label: "my.web", port: nil))
        for invalid in ["", "kiln.local", "web.kiln.local.evil.com", "web@kiln.local",
                        "web/kiln.local", "web\\kiln.local", "web.kiln.local:0",
                        "web.kiln.local:abc", "web.kiln.local:80:90", "[::1]:18080",
                        "web..kiln.local", "web.kiln.local:", "web.kiln.local:70000",
                        "wéb.kiln.local", "web.kiln.local: 80"] {
            precondition(DomainHost.parse(invalid) == nil, "must reject \(invalid)")
        }

        // DNS wire codec: exact answers, bounded parsing, no crash on junk.
        func dnsQuery(_ name: String, type: UInt16 = 1, qclass: UInt16 = 1,
                      id: UInt16 = 0x4B4E, flags: UInt16 = 0x0100,
                      qdcount: UInt16 = 1, opt: Bool = false,
                      nameBytes: [UInt8]? = nil) -> [UInt8] {
            var bytes: [UInt8] = []
            func u16(_ value: UInt16) {
                bytes.append(UInt8(value >> 8))
                bytes.append(UInt8(value & 0xFF))
            }
            u16(id); u16(flags); u16(qdcount); u16(0); u16(0); u16(opt ? 1 : 0)
            if let nameBytes {
                bytes.append(contentsOf: nameBytes)
            } else {
                for label in name.split(separator: ".", omittingEmptySubsequences: true) {
                    let part = Array(label.utf8)
                    bytes.append(UInt8(part.count))
                    bytes.append(contentsOf: part)
                }
                bytes.append(0)
            }
            u16(type); u16(qclass)
            if opt {
                bytes.append(0); u16(41); u16(1232); u16(0); u16(0); u16(0)
            }
            return bytes
        }
        func header(_ bytes: [UInt8], _ offset: Int) -> UInt16 {
            UInt16(bytes[offset]) << 8 | UInt16(bytes[offset + 1])
        }

        let known: Set<String> = ["web.kiln.local", "kiln.local"]
        let parsed = DNSMessage(bytes: dnsQuery("Web.Kiln.Local"))
        precondition(parsed != nil, "a well-formed query must parse")
        precondition(parsed?.id == 0x4B4E)
        precondition(parsed?.question.name == "web.kiln.local")
        precondition(parsed?.question.type == 1)
        precondition(parsed?.question.validName == true)
        precondition(parsed?.hasOPT == false)

        guard let parsed else { return }
        precondition(DNSMessage.answer(for: parsed.question, known: known) == .address)
        let addressReply = parsed.response(.address)
        precondition(header(addressReply, 0) == 0x4B4E, "the id is echoed")
        precondition(header(addressReply, 2) & 0x8000 != 0, "QR is set")
        precondition(header(addressReply, 2) & 0x0100 != 0, "RD is echoed")
        precondition(header(addressReply, 2) & 0x000F == 0, "NOERROR")
        precondition(header(addressReply, 4) == 1 && header(addressReply, 6) == 1)
        precondition(Array(addressReply[12...15]) == [3] + Array("Web".utf8),
                     "the question name keeps its case")
        let answerOffset = 12 + 16 + 4
        precondition(header(addressReply, answerOffset) == 0xC00C)
        precondition(header(addressReply, answerOffset + 2) == 1)
        precondition(header(addressReply, answerOffset + 4) == 1)
        precondition(header(addressReply, answerOffset + 6) == 0
            && header(addressReply, answerOffset + 8) == 1, "TTL is 1")
        precondition(header(addressReply, answerOffset + 10) == 4)
        precondition(Array(addressReply[(answerOffset + 12)...(answerOffset + 15)]) == [127, 0, 0, 1])

        // AAAA is NODATA for every name under the base, never ::1.
        guard let aaaa = DNSMessage(bytes: dnsQuery("web.kiln.local", type: 28)) else {
            preconditionFailure("AAAA query must parse")
        }
        precondition(DNSMessage.answer(for: aaaa.question, known: known) == .noData)
        let aaaaReply = aaaa.response(.noData)
        precondition(header(aaaaReply, 2) & 0x000F == 0, "AAAA is NOERROR")
        precondition(header(aaaaReply, 6) == 0, "AAAA has no answer")
        precondition(header(aaaaReply, 8) == 1, "NODATA carries the SOA")
        precondition(Array(aaaaReply.suffix(4)) == [0, 0, 0, 1], "negative TTL is 1")

        // Unknown names under the base are NXDOMAIN; names outside it REFUSED.
        guard let unknown = DNSMessage(bytes: dnsQuery("nope.kiln.local")),
              let outside = DNSMessage(bytes: dnsQuery("example.com"))
        else { preconditionFailure("queries must parse") }
        precondition(DNSMessage.answer(for: unknown.question, known: known) == .notFound)
        precondition(header(unknown.response(.notFound), 2) & 0x000F == 3)
        precondition(DNSMessage.answer(for: outside.question, known: known) == .refused)
        precondition(header(outside.response(.refused), 2) & 0x000F == 5)
        // The suffix test is on a label boundary.
        guard let lookalike = DNSMessage(bytes: dnsQuery("evilkiln.local")),
              let nested = DNSMessage(bytes: dnsQuery("kiln.local.evil.com"))
        else { preconditionFailure("queries must parse") }
        precondition(DNSMessage.answer(for: lookalike.question, known: known) == .refused)
        precondition(DNSMessage.answer(for: nested.question, known: known) == .refused)

        // The apex resolves to the proxy only, never to a container target.
        guard let apex = DNSMessage(bytes: dnsQuery("kiln.local")) else {
            preconditionFailure("apex query must parse")
        }
        precondition(DNSMessage.answer(for: apex.question, known: []) == .address)
        precondition(DNSMessage.answer(for: apex.question, known: [], serveIndex: false) == .notFound)

        // Non-A types: NODATA for a known name, NXDOMAIN for an unknown one.
        guard let txtKnown = DNSMessage(bytes: dnsQuery("web.kiln.local", type: 16)),
              let txtUnknown = DNSMessage(bytes: dnsQuery("nope.kiln.local", type: 16)),
              let axfr = DNSMessage(bytes: dnsQuery("kiln.local", type: 252)),
              let chaos = DNSMessage(bytes: dnsQuery("version.bind", type: 16, qclass: 3))
        else { preconditionFailure("queries must parse") }
        precondition(DNSMessage.answer(for: txtKnown.question, known: known) == .noData)
        precondition(DNSMessage.answer(for: txtUnknown.question, known: known) == .notFound)
        precondition(DNSMessage.answer(for: axfr.question, known: known) == .refused)
        precondition(DNSMessage.answer(for: chaos.question, known: known) == .refused)

        // EDNS: an OPT query gets exactly one OPT back, payload 1232.
        guard let edns = DNSMessage(bytes: dnsQuery("web.kiln.local", opt: true)) else {
            preconditionFailure("EDNS query must parse")
        }
        precondition(edns.hasOPT)
        let ednsReply = edns.response(.address)
        precondition(header(ednsReply, 10) == 1, "one additional record")
        let opt = Array(ednsReply.suffix(11))
        precondition(opt.count == 11 && opt[0] == 0 && header(opt, 1) == 41)
        precondition(header(opt, 3) == 1232)

        // Malformed input is dropped, never trapped: short, wrong counts,
        // responses, self/forward pointers, oversized labels and packets.
        precondition(DNSMessage(bytes: []) == nil)
        precondition(DNSMessage(bytes: Array(repeating: 0, count: 5000)) == nil)
        precondition(DNSMessage(bytes: dnsQuery("web.kiln.local", qdcount: 0)) == nil)
        precondition(DNSMessage(bytes: dnsQuery("web.kiln.local", qdcount: 2)) == nil)
        precondition(DNSMessage(bytes: dnsQuery("web.kiln.local", flags: 0x8100)) == nil)
        precondition(DNSMessage(bytes: dnsQuery("web.kiln.local").dropLast(4).map { $0 }) == nil)
        var loop: [UInt8] = [0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]
        loop += [0xC0, 0x0C, 0, 1, 0, 1]
        precondition(DNSMessage(bytes: loop) == nil, "a self pointer is rejected")
        var forward: [UInt8] = [0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]
        forward += [0xC0, 0xFF, 0, 1, 0, 1]
        precondition(DNSMessage(bytes: forward) == nil, "a forward pointer is rejected")
        precondition(DNSMessage(bytes: dnsQuery("", nameBytes: [64] + Array(repeating: 0x61, count: 64) + [0])) == nil)
        let repeatedLabel: [UInt8] = [63] + Array(repeating: UInt8(0x61), count: 63)
        let longName: [UInt8] = Array(repeating: repeatedLabel, count: 5).flatMap { $0 } + [0]
        precondition(DNSMessage(bytes: dnsQuery("", nameBytes: longName)) == nil)
        var invalidBytes: [UInt8] = [3]
        invalidBytes += Array("a b".utf8)
        invalidBytes += [4] + Array("kiln".utf8)
        invalidBytes += [5] + Array("local".utf8)
        invalidBytes += [0]
        guard let invalidName = DNSMessage(bytes: dnsQuery("", nameBytes: invalidBytes))
        else { preconditionFailure("the parser keeps a structurally valid name") }
        precondition(invalidName.question.validName == false)
        precondition(DNSMessage.answer(for: invalidName.question, known: known) == .notFound)

        guard CommandLine.arguments.contains("--apple") else { return }
        for cached in [false, true] {
            cache.invalidate(.apple)
            let requests = Counter()
            let start = ContinuousClock.now
            for _ in 0..<10 {
                for resource in [Resource.containers, .images] {
                    if !cached { cache.invalidate(.apple) }
                    let reply = await cache.load(.apple, resource) {
                        requests.increment()
                        return await Reply.request(.apple, [resource.rawValue])
                    }
                    precondition(reply.items != nil, reply.error ?? "No inventory")
                }
            }
            print("20 lookups, \(requests.count) engine requests, \(start.duration(to: .now))")
            precondition(requests.count == (cached ? 2 : 20))
        }
    }
}
