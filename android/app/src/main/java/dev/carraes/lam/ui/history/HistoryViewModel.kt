package dev.carraes.lam.ui.history

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.carraes.lam.items.*
import java.time.Instant
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.*
import dev.carraes.lam.ui.requests.requestType

data class HistoryState(
    val items: List<Item> = emptyList(),
    val query: HistoryQuery = HistoryQuery(),
    val loading: Boolean = false,
    val loadFailed: Boolean = false,
    val nextCursor: String? = null,
    val stale: Boolean = false,
    val lastSuccess: Instant? = null,
    val incomplete: Boolean = false,
)

class HistoryViewModel(private val repository: ItemRepository,
    reconciliations: StateFlow<Long> = MutableStateFlow(0L),
) : ViewModel() {
    private val mutableState = MutableStateFlow(HistoryState())
    val state = mutableState.asStateFlow()
    private var revision = 0L
    private var cache: Job? = null
    private var page: Job? = null
    private val fallback = MutableStateFlow(false)
    private var visible = false
    private var refreshPending = false
    private var headLoading = false
    private var paged = false

    init {
        viewModelScope.launch {
            reconciliations.drop(1).collect {
                if (visible) refreshNewest()
            }
        }
        viewModelScope.launch {
            repository.syncState.collect { sync ->
                mutableState.update { it.copy(stale = sync is SyncState.Stale, lastSuccess = when (sync) {
                    is SyncState.Current -> sync.lastSuccess
                    is SyncState.Stale -> sync.lastSuccess
                    else -> it.lastSuccess
                }) }
            }
        }
        select(HistoryQuery())
    }

    fun setQuery(query: String) = change(state.value.query.copy(query = query.takeIf { it.isNotBlank() }))
    fun setPriority(priority: PriorityDto?) = change(state.value.query.copy(priority = priority))
    fun setType(type: ItemTypeDto?) = change(state.value.query.copy(type = type))
    fun clearFilters() = change(state.value.query.copy(priority = null, type = null))
    fun refresh() { if (!state.value.loading) fetch(null) }
    fun loadMore() { state.value.nextCursor?.let { if (!state.value.loading) fetch(it) } }
    fun setVisible(value: Boolean) {
        val shown = value && !visible
        visible = value
        if (!value) refreshPending = false
        if (shown && !headLoading) refreshNewest()
    }

    // Merges the newest page on top, so rows already paged in (and the scroll over them) stay.
    private fun refreshNewest() {
        if (state.value.loading) refreshPending = true else fetch(null, merge = true)
    }

    private fun change(query: HistoryQuery) { if (query != state.value.query) select(query) }

    private fun select(query: HistoryQuery) {
        revision++
        refreshPending = false
        paged = false
        cache?.cancel()
        page?.cancel()
        fallback.value = false
        mutableState.update { it.copy(query = query, items = emptyList(), nextCursor = null, loading = false, loadFailed = false, incomplete = false) }
        val selected = revision
        cache = viewModelScope.launch {
            combine(repository.history(query), repository.cachedHistory, fallback) { remote, cached, incomplete ->
                if (incomplete) cached.filter { row ->
                    (query.priority == null || row.priority == query.priority) &&
                        (query.type == null || row.requestType == query.type) &&
                        (query.query.isNullOrBlank() || listOf(row.title, row.agentDisplay, row.body, row.origin, "${row.sourceHost}:${row.sourceProject}")
                            .any { it.contains(query.query.trim(), ignoreCase = true) })
                } else remote
            }.collect { items ->
                if (selected == revision) mutableState.update { it.copy(items = items.filter { row -> row.status != StatusDto.OPEN }
                    .sortedWith(compareByDescending<Item> { row -> row.effectiveClosureTime?.let(Instant::parse) }.thenByDescending { row -> row.id })) }
            }
        }
        fetch(null)
    }

    private fun fetch(cursor: String?, merge: Boolean = false) {
        val selected = revision
        val query = state.value.query
        headLoading = cursor == null
        mutableState.update { it.copy(loading = true, loadFailed = false) }
        page = viewModelScope.launch {
            val result = repository.refreshHistory(query, cursor, merge)
            if (selected == revision) {
                headLoading = false
                fallback.value = !result.succeeded
                val keepCursor = merge && paged
                if (result.succeeded) paged = true
                mutableState.update {
                    it.copy(loading = false, loadFailed = !result.succeeded, incomplete = !result.succeeded,
                        nextCursor = if (result.succeeded && !keepCursor) result.nextCursor else it.nextCursor)
                }
                if (refreshPending && visible) {
                    refreshPending = false
                    fetch(null, merge = true)
                }
            }
        }
    }
}

val Item.effectiveClosureTime: String? get() = if (status == StatusDto.EXPIRED) expiresAt else resolvedAt
