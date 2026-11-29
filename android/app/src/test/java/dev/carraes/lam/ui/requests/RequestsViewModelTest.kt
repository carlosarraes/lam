package dev.carraes.lam.ui.requests

import dev.carraes.lam.items.*
import dev.carraes.lam.ui.agentColor
import dev.carraes.lam.ui.theme.MutedBurgundy
import java.time.Clock
import java.time.Instant
import java.time.ZoneOffset
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.*
import kotlinx.coroutines.test.*
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class RequestsViewModelTest {
    @Test fun rowMoveToPendingKeepsFyiUnseenAndUpdatesBothLists() = runTest {
        val repo = RequestsFakeRepository().apply {
            openItems.value = listOf(request("notice").copy(kind = ItemKindDto.FYI))
            syncState.value = SyncState.Current(now)
        }
        val requests = RequestsViewModel(repo, { true }, fixedClock)
        val pending = RequestsViewModel(repo, { true }, fixedClock, pending = true)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { requests.state.collect() }
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { pending.state.collect() }
        runCurrent()

        requests.togglePending("notice")
        runCurrent()

        assertEquals(listOf("notice" to true), repo.pendingCalls)
        assertEquals(0, repo.seenCalls)
        assertTrue(requests.state.value.items.isEmpty())
        assertEquals("notice", pending.state.value.items.single().id)
        assertEquals(StatusDto.OPEN, pending.state.value.items.single().status)
        assertNull(pending.state.value.items.single().seenAt)

        pending.togglePending("notice")
        runCurrent()

        assertEquals(listOf("notice" to true, "notice" to false), repo.pendingCalls)
        assertEquals(0, repo.seenCalls)
        assertTrue(pending.state.value.items.isEmpty())
        assertNull(requests.state.value.items.single().pendingAt)
    }

    @Test fun rowMoveBlocksDuplicateTapsAndStaleOrMissingItems() = runTest {
        val repo = RequestsFakeRepository().apply {
            openItems.value = listOf(request("request"))
            syncState.value = SyncState.Current(now)
            pendingGate = CompletableDeferred()
        }
        val vm = RequestsViewModel(repo, { true }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()

        vm.togglePending("missing")
        vm.togglePending("request")
        vm.togglePending("request")
        runCurrent()

        assertEquals(listOf("request" to true), repo.pendingCalls)
        assertFalse(vm.state.value.actionsEnabled)
        repo.pendingGate!!.complete(Unit)
        runCurrent()
        assertTrue(vm.state.value.actionsEnabled)

        repo.openItems.value = listOf(request("request"))
        runCurrent()
        repo.syncState.value = SyncState.Stale(now, ApiError.Transport("offline"))
        vm.togglePending("request")
        runCurrent()
        assertEquals(1, repo.pendingCalls.size)
        assertEquals(0, repo.seenCalls)
    }

    @Test fun failedRowMoveEmitsFeedbackAndRetainsItemForFalseAndThrownFailures() = runTest {
        for (error in listOf(null, IllegalStateException("local failure"))) {
            val repo = RequestsFakeRepository().apply {
                openItems.value = listOf(request("request"))
                syncState.value = SyncState.Current(now)
                pendingSucceeds = false
                pendingError = error
            }
            val vm = RequestsViewModel(repo, { true }, fixedClock)
            backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
            runCurrent()
            val feedback = backgroundScope.async(start = CoroutineStart.UNDISPATCHED) { vm.pendingFailures.first() }

            vm.togglePending("request")
            runCurrent()

            assertEquals(Unit, feedback.await())
            assertNull(vm.state.value.items.single().pendingAt)
            assertTrue(vm.state.value.actionsEnabled)
            assertEquals(0, repo.seenCalls)
        }
    }

    @Test fun requestsAndPendingShowSeparateOpenLanes() = runTest {
        val repo = RequestsFakeRepository().apply { openItems.value = listOf(
            request("request"), request("pending").copy(pendingAt = "2026-09-04T12:00:00Z"),
            request("closed").copy(pendingAt = "2026-09-04T12:00:00Z", status = StatusDto.RESOLVED)) }
        val requests = RequestsViewModel(repo, { true }, fixedClock)
        val pending = RequestsViewModel(repo, { true }, fixedClock, pending = true)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { requests.state.collect() }
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { pending.state.collect() }
        runCurrent()
        assertEquals(listOf("request"), requests.state.value.items.map { it.id })
        assertEquals(listOf("pending"), pending.state.value.items.map { it.id })

        repo.openItems.value = repo.openItems.value.map { it.copy(pendingAt = null) }
        runCurrent()
        assertEquals(setOf("request", "pending"), requests.state.value.items.map { it.id }.toSet())
        assertTrue(pending.state.value.items.isEmpty())
    }

    @Test fun pendingCountsSeparateFyiFromLegacyLowRequests() = runTest {
        val repo = RequestsFakeRepository().apply { openItems.value = listOf(
            request("legacy").copy(priority = PriorityDto.LOW), request("notice").copy(kind = ItemKindDto.FYI),
            request("seen").copy(kind = ItemKindDto.FYI, status = StatusDto.DISMISSED)) }
        val vm = RequestsViewModel(repo, { true }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()
        assertEquals(1, vm.state.value.actionableCount)
        assertEquals(1, vm.state.value.informationalCount)
    }
    @Test fun fyiWithoutRecommendationDoesNotWarn() {
        val dto = kotlinx.serialization.json.Json.decodeFromString<ItemDto>("""
            {"id":"fyi","kind":"fyi","title":"Update","body":"Read me","source_host":"host",
            "source_project":"lam","priority":"normal","choices":[],"checks":[],"link":"",
            "status":"open","response_choice":null,"response_text":null,"response_by":null,
            "created_at":"2026-09-04T11:55:00Z","resolved_at":null,"expires_at":null,"version":1}
        """)
        assertFalse(ItemMapper.toItem(ItemMapper.toEntity(dto)).missingRecommendation)
    }
    @Before fun setup() { Dispatchers.setMain(StandardTestDispatcher()) }
    @After fun teardown() { Dispatchers.resetMain() }

    @Test fun loadingEmptyAndStaleRetainCachedItemsAndDisableActions() = runTest {
        val repo = RequestsFakeRepository()
        val vm = RequestsViewModel(repo, { repo.refresh() }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()
        assertTrue(vm.state.value.loading)
        repo.syncState.value = SyncState.Current(now)
        runCurrent()
        assertFalse(vm.state.value.loading)
        assertTrue(vm.state.value.items.isEmpty())
        repo.openItems.value = listOf(request("cached"))
        repo.syncState.value = SyncState.Stale(now, Exception("offline"))
        runCurrent()
        assertEquals("cached", vm.state.value.items.single().id)
        assertEquals(now, vm.state.value.lastSuccess)
        assertFalse(vm.state.value.actionsEnabled)
        assertTrue(vm.state.value.stale)
        repo.openItems.value = emptyList()
        runCurrent()
        assertTrue(vm.state.value.stale)
        assertFalse(vm.state.value.loading)
    }

    @Test fun searchesTitleAgentAndBodyAndCombinesTypePriorityFilters() = runTest {
        val repo = RequestsFakeRepository()
        repo.openItems.value = listOf(request("low").copy(priority = PriorityDto.LOW),
            request("critical").copy(priority = PriorityDto.CRITICAL, body = "Unique deployment text"),
            request("check").copy(name = "Reviewer", checks = listOf(CheckDto("Run tests", false, null))))
        val vm = RequestsViewModel(repo, { true }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()
        assertEquals(listOf("critical", "check", "low"), vm.state.value.items.map { it.id })
        for ((query, id) in listOf("CRITICAL" to "critical", "reviewer" to "check", " deployment " to "critical")) {
            vm.setQuery(query); runCurrent(); assertEquals(id, vm.state.value.items.single().id)
        }
        vm.setQuery(""); vm.setType(ItemTypeDto.CHECKLIST); vm.setPriority(PriorityDto.CRITICAL)
        runCurrent(); assertTrue(vm.state.value.items.isEmpty())
        vm.setPriority(null); runCurrent(); assertEquals("check", vm.state.value.items.single().id)
        vm.clearFilters(); runCurrent(); assertEquals(3, vm.state.value.items.size)
    }

    @Test fun sortsNewestWithinPriorityAndExcludesClosedItems() = runTest {
        val repo = RequestsFakeRepository()
        repo.openItems.value = listOf(request("old"), request("closed").copy(status = StatusDto.RESOLVED),
            request("new").copy(createdAt = "2026-09-04T11:59:00Z"))
        val vm = RequestsViewModel(repo, { true }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()
        assertEquals(listOf("new", "old"), vm.state.value.items.map { it.id })
    }

    @Test fun cardsUseStableAgentColorsAndOnlyDecisionsWarnAboutMissingRecommendation() {
        val decision = request("decision")
        assertEquals(agentColor(decision), agentColor(decision.copy(id = "other")))
        assertEquals(agentColor(decision), agentColor(decision.copy(priority = PriorityDto.LOW)))
        assertEquals(MutedBurgundy, agentColor(decision.copy(priority = PriorityDto.CRITICAL)))
        assertTrue(decision.missingRecommendation)
        assertFalse(decision.copy(checks = listOf(CheckDto("Test", false, null))).missingRecommendation)
        assertFalse(decision.copy(recommendation = "Proceed").missingRecommendation)
        assertEquals("host:project", decision.copy(name = null).agentDisplay)
        assertEquals("5m", requestAge(decision, now))
    }

    @Test fun refreshUsesReconciliation() = runTest {
        val repo = RequestsFakeRepository()
        val vm = RequestsViewModel(repo, { repo.refresh() }, fixedClock)
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        vm.refresh(); runCurrent()
        assertEquals(1, repo.refreshes)
        assertTrue(vm.state.value.actionsEnabled)
    }

    @Test fun ageTicksWhileObservedAndStopsWithoutSubscribersWithoutNetworkPolling() = runTest {
        var instant = now
        var reads = 0
        val clock = object : Clock() {
            override fun getZone() = ZoneOffset.UTC
            override fun withZone(zone: java.time.ZoneId): Clock = this
            override fun instant(): Instant { reads++; return instant }
        }
        val repo = RequestsFakeRepository()
        val vm = RequestsViewModel(repo, { repo.refresh() }, clock)
        val observer = backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { vm.state.collect() }
        runCurrent()
        assertEquals(now, vm.state.value.now)
        instant = now.plusSeconds(60)
        advanceTimeBy(60_000); runCurrent()
        assertEquals(instant, vm.state.value.now)
        observer.cancel(); runCurrent()
        val readCount = reads
        advanceTimeBy(300_000); runCurrent()
        assertEquals(readCount, reads)
        assertEquals(0, repo.refreshes)
    }
}

internal val now: Instant = Instant.parse("2026-09-04T12:00:00Z")
internal val fixedClock: Clock = Clock.fixed(now, ZoneOffset.UTC)
internal fun request(id: String) = Item(id, "Builder", id, "Body never previewed", "host", "project",
    PriorityDto.NORMAL, listOf("Approve", "Reject"), emptyList(), null, null, "", StatusDto.OPEN,
    null, null, null, "2026-09-04T11:55:00Z", null, null, 1)

internal class RequestsFakeRepository : ItemRepository {
    override val openItems = MutableStateFlow<List<Item>>(emptyList())
    override val syncState = MutableStateFlow<SyncState>(SyncState.Idle)
    override val errors = emptyFlow<Exception>()
    var refreshes = 0
    var gate: CompletableDeferred<Unit>? = null
    var succeeds = true
    override suspend fun refresh(): Boolean {
        refreshes++; syncState.value = SyncState.Refreshing; gate?.await()
        syncState.value = if (succeeds) SyncState.Current(now) else SyncState.Stale(now, Exception("offline"))
        return succeeds
    }
    override fun item(id: String) = openItems.map { items -> items.find { it.id == id } }
    override fun history(query: HistoryQuery) = flowOf(emptyList<Item>())
    override val cachedHistory = flowOf(emptyList<Item>())
    override suspend fun refreshItem(id: String) = false
    override suspend fun refreshHistory(query: HistoryQuery, cursor: String?, merge: Boolean) = HistoryResult(false, null)
    override suspend fun answer(id: String, answer: FinalAnswer) = false
    val pendingCalls = mutableListOf<Pair<String, Boolean>>()
    var pendingGate: CompletableDeferred<Unit>? = null
    var pendingSucceeds = true
    var pendingError: Exception? = null
    var seenCalls = 0
    override suspend fun setPending(id: String, pending: Boolean): Boolean {
        pendingCalls += id to pending
        pendingGate?.await()
        pendingError?.let { throw it }
        if (pendingSucceeds) openItems.value = openItems.value.map {
            if (it.id == id) it.copy(pendingAt = if (pending) now.toString() else null) else it
        }
        return pendingSucceeds
    }
    override suspend fun setCheck(id: String, index: Int, done: Boolean) = false
    override suspend fun unpair() = Unit
    override suspend fun markSeen(id: String, version: Long): Boolean { seenCalls++; return false }
}
