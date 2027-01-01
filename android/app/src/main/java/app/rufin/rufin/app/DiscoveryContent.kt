package app.rufin.rufin.app

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items as gridItems
import androidx.compose.foundation.lazy.grid.rememberLazyGridState
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.rufin.rufin.core.translate
import app.rufin.rufin.player.PlayerConnection
import app.rufin.rufin.shared.library.QueuePlacement
import app.rufin.rufin.shared.rufin_core.SourceOwner
import app.rufin.rufin.shared.sources.*
import app.rufin.rufin.ui.*
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
@Composable
internal fun DiscoveryContent(model: RufinConnection, player: PlayerConnection, charts: Boolean, filter: String) {
    val runtime = model.service?.runtime?.value?.getOrNull() ?: return
    val source = remember(runtime) { runtime.source() }
    DisposableEffect(source) { onDispose { source.destroy() } }
    val services = remember(source, charts) {
        source.musidDiscoveryProviders().filter { if (charts) it.supportsCharts else it.supportsPlaylists }
    }
    if (services.isEmpty()) {
        Text(translate("Nothing here yet"), Modifier.padding(16.dp))
        return
    }
    var selectedProvider by rememberSaveable(charts) { mutableStateOf(services.first().id) }
    val provider = selectedProvider.takeIf { id -> services.any { it.id == id } } ?: services.first().id
    var menu by remember { mutableStateOf<String?>(null) }
    Column(Modifier.fillMaxSize()) {
        LazyRow {
            item { TextButton({ menu="daily" }) { Text(translate("Daily mix")) } }
            item { TextButton({ menu="favorites" }) { Text(translate("Favorites")) } }
            item { MusidAccountButton(model) }
            if (player.currentId?.mediaUri != null) item { TextButton({ menu="versions" }) { Text(translate("Versions")) } }
        }
        menu?.let { op -> MusidChoices(model, source, player.currentId?.mediaUri.orEmpty(),op) { menu=null } }
        LazyRow(contentPadding = PaddingValues(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            items(services, key = { it.id }) { service ->
                ChoiceChip(provider == service.id, { selectedProvider = service.id }, { Text(translate(service.name)) })
            }
        }
        key(provider) {
            if (charts) ChartBrowser(model, player, source, provider, filter.trim())
            else PlaylistBrowser(model, player, source, provider, filter.trim())
        }
    }
}

@Composable
private fun ChartBrowser(model: RufinConnection, player: PlayerConnection, source: SourceOwner, provider: String, filter: String) {
    var boards by remember { mutableStateOf<List<MusidChartSummary>?>(null) }
    var failure by remember { mutableStateOf<Throwable?>(null) }
    var retry by remember { mutableIntStateOf(0) }
    LaunchedEffect(retry) {
        failure = null
        try { boards = source.musidListCharts(provider) }
        catch (cancelled: CancellationException) { throw cancelled }
        catch (error: Exception) { failure = error }
    }
    val choices = boards
    if (choices == null) {
        failure?.let { ErrorRow(it, translate("Retry")) { retry++ } } ?: PageLoading()
        return
    }
    if (choices.isEmpty()) {
        Text(translate("Nothing here yet"), Modifier.padding(16.dp))
        return
    }
    var selected by rememberSaveable { mutableStateOf(choices.first().chartId) }
    val chart = choices.find { it.chartId == selected } ?: choices.first()
    LazyRow(contentPadding = PaddingValues(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        items(choices) { board ->
            ChoiceChip(chart == board, { selected = board.chartId }, { Text(board.title) })
        }
    }
    key(chart.chartId) {
        DiscoveryTracks(model, player, chart.title, filter) { save -> source.musidChartTracks(provider, chart.chartId, save) }
    }
}

@Composable
private fun PlaylistBrowser(model: RufinConnection, player: PlayerConnection, source: SourceOwner, provider: String, keyword: String) {
    var tags by remember { mutableStateOf<List<MusidPlaylistCategoryInfo>>(emptyList()) }
    var category by rememberSaveable { mutableStateOf("") }
    LaunchedEffect(provider) {
        try { tags = source.musidPlaylistCategories(provider).sortedByDescending { it.hot } }
        catch (cancelled: CancellationException) { throw cancelled }
        catch (_: Exception) { tags = emptyList() }
    }
    key(category, keyword) {
        val grid = rememberLazyGridState()
        var selected by remember { mutableStateOf<MusidPlaylistSummary?>(null) }
        val opened = selected
        val lists = remember { mutableStateListOf<MusidPlaylistSummary>() }
        var page by remember { mutableStateOf(1u) }
        var retry by remember { mutableIntStateOf(0) }
        var loading by remember { mutableStateOf(true) }
        var more by remember { mutableStateOf(true) }
        var failure by remember { mutableStateOf<Throwable?>(null) }
        LaunchedEffect(page, retry) {
            loading = true
            failure = null
            if (keyword.isNotEmpty() && page == 1u) delay(300)
            try {
                val result = source.musidBrowsePlaylists(provider, category, keyword, page, 24u)
                val seen = lists.mapTo(mutableSetOf()) { it.playlistId }
                val added = result.filter { seen.add(it.playlistId) }
                lists.addAll(added)
                more = added.isNotEmpty()
            } catch (cancelled: CancellationException) { throw cancelled }
            catch (error: Exception) { failure = error }
            finally { loading = false }
        }
        if (opened != null) {
            BackHandler { selected = null }
            TextButton({ selected = null }) { Text(translate("Back")) }
            DiscoveryTracks(model, player, opened.title, "") { save ->
                source.musidPlaylistTracks(provider, opened.playlistId, save, opened.artworkUrl.takeIf { save != null })
            }
        } else {
            if (keyword.isEmpty() && tags.isNotEmpty()) LazyRow(contentPadding = PaddingValues(horizontal = 12.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                item { ChoiceChip(category.isEmpty(), { category = "" }, { Text(translate("Recommended")) }) }
                items(tags) { tag -> ChoiceChip(category == tag.id, { category = tag.id }, { Text(tag.name) }) }
            }
            LazyVerticalGrid(GridCells.Adaptive(138.dp), state = grid,
                contentPadding = PaddingValues(start = 14.dp, end = 14.dp, top = 8.dp, bottom = 16.dp + LocalPlayerBottomPadding.current),
                horizontalArrangement = Arrangement.spacedBy(12.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
                gridItems(lists, key = { it.playlistId }) { list ->
                    Column(Modifier.clickable { selected = list }, verticalArrangement = Arrangement.spacedBy(5.dp)) {
                        val image = rememberArtwork(list.artworkBinding, player, with(LocalDensity.current) { 180.dp.roundToPx() })
                        Artwork(image, Modifier.fillMaxWidth().aspectRatio(1f))
                        Text(list.title, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleSmall)
                        list.creator?.let { Text(it, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall) }
                    }
                }
                item(span = { GridItemSpan(maxLineSpan) }) {
                    Box(Modifier.fillMaxWidth().padding(12.dp), contentAlignment = Alignment.Center) {
                        val error = failure
                        when {
                            loading -> CircularProgressIndicator()
                            error != null -> ErrorRow(error, translate("Retry")) { retry++ }
                            lists.isEmpty() -> Text(translate("No results"))
                            more -> TextButton({ loading = true; page++ }) { Text(translate("Load More")) }
                        }
                    }
                }
            }
        }
    }
}

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
@Composable
private fun DiscoveryTracks(model: RufinConnection, player: PlayerConnection, title: String, filter: String,
    fetch: suspend (String?) -> List<MusidBrowseTrack>) {
    var tracks by remember { mutableStateOf<List<MusidBrowseTrack>?>(null) }
    var failure by remember { mutableStateOf<Throwable?>(null) }
    var refresh by remember { mutableIntStateOf(0) }
    var saving by remember { mutableStateOf(false) }
    var version by remember { mutableStateOf<String?>(null) }
    version?.let { uri ->
        val runtime = model.service?.runtime?.value?.getOrNull()
        if (runtime != null) {
            val owner = remember(runtime) { runtime.source() }
            DisposableEffect(owner) { onDispose { owner.destroy() } }
            MusidChoices(model,owner,uri,"versions") { version=null }
        }
    }
    LaunchedEffect(refresh) {
        tracks = null
        failure = null
        try { tracks = fetch(null) }
        catch (cancelled: CancellationException) { throw cancelled }
        catch (error: Exception) { failure = error }
    }
    val rows = tracks
    if (rows == null) {
        failure?.let { ErrorRow(it, translate("Retry")) { refresh++ } } ?: PageLoading()
        return
    }
    val visible = remember(rows, filter) { rows.filter { it.title.contains(filter, true) || it.artist.contains(filter, true) } }
    fun play(placement: QueuePlacement) = model.runAction {
        model.connectedService().playRequest {
            model.browse.library?.playDiscoveryTracks(visible.map { it.mediaUri }, placement)
        }
    }
    LazyColumn(contentPadding = PaddingValues(bottom = LocalPlayerBottomPadding.current + 12.dp)) {
        item {
            Row(Modifier.padding(horizontal = 14.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(title, Modifier.weight(1f), style = MaterialTheme.typography.titleLarge, maxLines = 2, overflow = TextOverflow.Ellipsis)
                IconButton({ refresh++ }) { RufinIcon("rufin-view-refresh-symbolic", translate("Refresh")) }
            }
            LazyRow(contentPadding = PaddingValues(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                item { Button({ play(QueuePlacement.Replace(0UL)) }, enabled = visible.isNotEmpty()) { Text(translate("Play All")) } }
                item { FilledTonalButton({ play(QueuePlacement.End) }, enabled = visible.isNotEmpty()) { Text(translate("Add to Queue")) } }
                item { TextButton({ model.runAction {
                    saving = true
                    try { fetch(title); model.showFeedback(translate("Saved to Playlists")) }
                    finally { saving = false }
                } }, enabled = !saving && rows.isNotEmpty()) {
                    val label = if (filter.isNotBlank()) translate("Save entire chart") else translate("Save to Playlists")
                    Text(label + " (" + rows.size + ")")
                } }
            }
            if (visible.isEmpty()) Text(translate("No results"), Modifier.padding(16.dp))
        }
        itemsIndexed(visible) { index, track ->
            Row(Modifier.fillMaxWidth().clickable { play(QueuePlacement.Replace(index.toULong())) }.padding(12.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                IconButton({ version=track.mediaUri }) { RufinIcon("rufin-view-more-symbolic", translate("Versions")) }
                Text(track.rank.toString(), color = MaterialTheme.colorScheme.primary)
                Artwork(rememberArtwork(track.artworkBinding, player, with(LocalDensity.current) { 44.dp.roundToPx() }), Modifier.size(44.dp))
                Column(Modifier.weight(1f)) {
                    Text(track.title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleMedium)
                    Text(listOf(track.artist, track.album).filter(String::isNotBlank).joinToString(" · "), maxLines = 1,
                        overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                val seconds = track.durationMillis / 1000
                if (seconds > 0) Text((seconds / 60).toString() + ":" + (seconds % 60).toString().padStart(2, '0'), style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}
