package app.rufin.rufin.app

import android.graphics.BitmapFactory
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.foundation.text.input.TextFieldState
import app.rufin.rufin.sources.SourceSecretField
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import app.rufin.rufin.core.translate
import app.rufin.rufin.shared.library.QueuePlacement
import app.rufin.rufin.shared.rufin_core.MusidPick
import app.rufin.rufin.shared.rufin_core.SourceOwner
import app.rufin.rufin.shared.sources.*
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

@Composable
private fun Sheet(title: String, close: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    Dialog(onDismissRequest = close) {
        Surface(shape = MaterialTheme.shapes.extraLarge, tonalElevation = 6.dp) {
            Column(Modifier.fillMaxWidth().padding(18.dp)) {
                Text(title, style = MaterialTheme.typography.titleLarge)
                Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp), content = content)
                TextButton(close) { Text(translate("Close")) }
            }
        }
    }
}

@Composable
private fun Select(label: String, options: List<String>, index: Int, select: (Int) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        OutlinedButton({ open=true }, enabled=options.isNotEmpty()) {
            Text(label + " · " + options.getOrNull(index).orEmpty(), maxLines=2)
        }
        DropdownMenu(open,{ open=false }, Modifier.heightIn(max=380.dp)) {
            options.forEachIndexed { i, text ->
                DropdownMenuItem({Text(text)}, {open=false; select(i)})
            }
        }
    }
}

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
@Composable
internal fun MusidAccountButton(model: RufinConnection) {
    var open by remember { mutableStateOf(false) }
    TextButton({open=true}) { Text(translate("Service Accounts")) }
    if (!open) return
    val runtime=model.service?.runtime?.value?.getOrNull() ?: return
    val source=remember(runtime){runtime.source()}
    DisposableEffect(source){onDispose {source.destroy()}}
    var revision by remember {mutableIntStateOf(0)}
    var retrySearch by remember { mutableStateOf(false) }
    var accounts by remember { mutableStateOf<List<MusidProviderStatus>>(emptyList()) }
    var login by remember { mutableStateOf<Pair<String,String>?>(null) }
    var error by remember { mutableStateOf("") }
    val scope=rememberCoroutineScope()
    fun action(block:suspend ()->Unit) {
        scope.launch {
            try { error=""; block(); revision++ }
            catch(e:CancellationException){throw e}
            catch(e:Exception){error=e.message.orEmpty()}
        }
    }
    LaunchedEffect(revision) {
        try { accounts=source.musidProviderStatuses() }
        catch(e:CancellationException){throw e}
        catch(e:Exception){error=e.message.orEmpty()}
    }
    Sheet(translate("Service Accounts"),{open=false}) {
        val failures = source.musidSearchFailures()
        if (failures.isNotEmpty()) {
            Text(translate(if (failures.first() == "all") "All services failed" else "Some services failed") +
                " · " + failures.drop(1).joinToString { translate(it) })
            TextButton({ retrySearch = true }) { Text(translate("Retry failed services")) }
        }
        if (retrySearch) MusidChoices(model, source, "", "retry") { retrySearch = false }
        if (error.isNotBlank()) Text(error,color=MaterialTheme.colorScheme.error)
        val policies=listOf("" to translate("Automatic"), "local" to translate("Prefer local files"),
            "cached" to translate("Prefer downloads"), "album" to translate("Keep album source"),
            "lossless" to translate("Prefer lossless")) + source.musidDiscoveryProviders().map{it.id to translate(it.name)}
        Select(translate("Playback source"),policies.map{it.second},policies.indexOfFirst{it.first==source.musidPolicy()}) {
            action {source.musidChoose("","policy",policies[it].first)}
        }
        if (accounts.isEmpty() && error.isEmpty()) LinearProgressIndicator()
        accounts.forEach { account ->
            val info=account.info
            val signed=account.login as? MusidLoginState.LoggedIn
            HorizontalDivider()
            val health=source.musidProviderHealth(info.id)
            Text(translate(info.name)+" · "+answered(health.state)+" · "+health.ms+" ms",style=MaterialTheme.typography.titleSmall)
            if (signed!=null) {
                Text(signed.displayName ?: translate("Signed in"))
                TextButton({action {source.musidLogout(info.id)}}){Text(translate("Sign Out"))}
            } else {
                if (account.login is MusidLoginState.Expired) Text(translate("Expired"))
                if (info.supportsQrLogin) TextButton({login=info.id to "qr"}){Text(translate("QR Login"))}
                if (info.supportsWechatQrLogin) TextButton({login=info.id to "wechat"}){Text(translate("WeChat QR"))}
                if (info.supportsCookieLogin) TextButton({login=info.id to "cookie"}){Text(translate("Cookies"))}
            }
        }
        key(revision) { SyncPanel(source); LxPanel(source) }
    }
    login?.let { (id,method) ->
        var message by remember {mutableStateOf("")}
        val cookie = remember(id) { TextFieldState() }
        var qr by remember {mutableStateOf<MusidQrSession?>(null)}
        var retry by remember {mutableIntStateOf(0)}
        Sheet(translate("Sign in"),{login=null}) {
            if (method=="cookie"){
                SourceSecretField("Cookies", cookie)
                Button({ action {
                    source.musidSetCookiesAsync(id, cookie.text.toString())
                    cookie.edit { replace(0, length, "") }
                    login = null
                } }, enabled = cookie.text.isNotBlank()) {
                    Text(translate("Sign in"))
                }
            }else{
                LaunchedEffect(id,method,retry){
                    try {
                        qr=null
                        val q=if(method=="wechat")source.musidStartWechatQrLogin(id) else source.musidStartQrLogin(id)
                        qr=q
                        while(true){
                            delay(2000)
                            val poll=source.musidPollQrLogin(id,q.key)
                            message=poll.message
                            when(poll.state){
                                MusidQrPollState.SUCCESS->{revision++;login=null;break}
                                MusidQrPollState.EXPIRED,MusidQrPollState.FAILED->break
                                else->Unit
                            }
                        }
                    }catch(e:CancellationException){throw e}
                    catch(e:Exception){message=e.message.orEmpty()}
                }
                qr?.let{ q ->
                    val bitmap=remember(q){BitmapFactory.decodeByteArray(q.pngBytes,0,q.pngBytes.size)}
                    bitmap?.let{Image(it.asImageBitmap(),translate("QR Login"),Modifier.size(230.dp))}
                }
                Text(message)
                TextButton({retry++}){Text(translate("Refresh"))}
            }
        }
    }
}

@Composable
private fun LxPanel(source:SourceOwner) {
    var state by remember {mutableStateOf<MusidLxState?>(null)}
    var url by remember {mutableStateOf("")}
    var error by remember {mutableStateOf("")}
    val scope=rememberCoroutineScope()
    fun update(block:suspend ()->Unit){
        scope.launch{
            try{error="";block();state=source.musidLxStateAsync()}
            catch(e:CancellationException){throw e}
            catch(e:Exception){error=e.message.orEmpty()}
        }
    }
    LaunchedEffect(source){update{}}
    val lx=state ?: return
    HorizontalDivider()
    Text(translate("LX Music Custom Sources"))
    if (!lx.nodeAvailable) Text(translate("This device cannot run Node.js scripts."))
    if (error.isNotEmpty()) Text(error)
    OutlinedTextField(url,{url=it},label={Text("URL")},singleLine=true)
    TextButton({update{source.musidLxImportUrlPublic(url.trim());url=""}},enabled=url.isNotBlank()){Text(translate("Import"))}
    lx.scripts.forEach{script->
        Text(script.name+" · "+script.version)
        Row{
            Switch(script.enabled,{enabled->update{source.musidLxSetEnabledAsync(script.id,enabled)}},enabled=lx.nodeAvailable || script.enabled)
            TextButton({update{source.musidLxMoveAsync(script.id,-1)}}){Text("↑")}
            TextButton({update{source.musidLxRemoveAsync(script.id)}}){Text(translate("Remove"))}
        }
    }
}

@Composable
private fun SyncPanel(source:SourceOwner){
    var services by remember {mutableStateOf<List<MusidProviderInfo>>(emptyList())}
    var swap by remember {mutableStateOf(false)}
    var open by remember {mutableStateOf(false)}
    var error by remember {mutableStateOf("")}
    LaunchedEffect(source){
        try {services=source.musidSyncProviders()}
        catch(e:CancellationException){throw e}
        catch(e:Exception){error=e.message.orEmpty()}
    }
    HorizontalDivider()
    TextButton({open=!open}){Text(translate("Sync Playlists"))}
    if (!open) return
    if (error.isNotBlank()) Text(error)
    var history by remember {mutableStateOf(source.musidSyncHistory())}
    val scope=rememberCoroutineScope()
    TextButton({scope.launch{
        try {source.musidSchedule(null,0u);history=source.musidSyncHistory()}
        catch(e:CancellationException){throw e}
        catch(e:Exception){error=e.message.orEmpty()}
    }}){ Text(translate("Stop schedule")) }
    if(history.isNotEmpty()) Text(history.take(5).joinToString("\n"))
    if(services.size<2){Text(translate("Sign in to two music services first."));return}
    val a=services[if(swap)1 else 0]
    val b=services[if(swap)0 else 1]
    var busy by remember {mutableStateOf(false)}
    TextButton({swap=!swap},enabled=!busy){Text(translate(a.name)+" → "+translate(b.name)+" ⇄")}
    key(swap){
        var from by remember {mutableStateOf<List<MusidSyncCollection>>(emptyList())}
        var to by remember {mutableStateOf<List<MusidSyncCollection>>(emptyList())}
        var i by remember {mutableIntStateOf(0)}
        var j by remember {mutableIntStateOf(0)}
        var mode by remember {mutableIntStateOf(0)}
        var plans by remember {mutableStateOf<List<MusidSyncPlan>>(emptyList())}
        var result by remember {mutableStateOf("")}
        var days by remember {mutableIntStateOf(0)}
        val options=MusidSyncOptions(
            if(mode==1) MusidSyncDirection.BIDIRECTIONAL else MusidSyncDirection.SOURCE_TO_TARGET,
            if(mode==2) MusidSyncPolicy.MIRROR else MusidSyncPolicy.ADDITIVE)
        fun action(work:suspend ()->Unit){
            if(busy)return
            busy=true
            scope.launch {
                try {error="";work();history=source.musidSyncHistory()}
                catch(e:CancellationException){throw e}
                catch(e:Exception){error=e.message.orEmpty()}
                finally{busy=false}
            }
        }
        LaunchedEffect(swap){
            try {from=source.musidSyncCollections(a.id);to=source.musidSyncCollections(b.id)}
            catch(e:CancellationException){throw e}
            catch(e:Exception){error=e.message.orEmpty()}
        }
        if (busy) {
            LinearProgressIndicator()
            TextButton({source.musidSyncCancel()}){Text(translate("Stop"))}
        } else {
            Select(translate("From"),from.map{it.name},i){i=it;plans=emptyList()}
            Select(translate("To"),to.map{it.name},j){j=it;plans=emptyList()}
            Select(translate("Direction"),listOf(translate("One way"),translate("Both ways"),translate("Remove them")),mode){mode=it;plans=emptyList()}
            Button({action{
                result=""
                plans=source.musidSyncPlan(from[i],MusidSyncTarget.Existing(to[j]),options)
            }},enabled=from.isNotEmpty() && to.isNotEmpty()){Text(translate("Preview"))}
            plans.forEach {plan ->
                Text(plan.source.name+" · +"+plan.additions+" −"+plan.removals+" ✓"+plan.alreadyPresent)
                Text((plan.conflicts.map{"⚠ "+it}+plan.toAdd.map{"+ "+it}+plan.toRemove.map{"− "+it}).joinToString("\n"))
            }
            if(plans.isNotEmpty()){
                Button({action{
                    val run=plans
                    plans=emptyList()
                    result=source.musidSyncRun(run,options).joinToString("\n"){
                        it.targetName+" +"+it.added+" −"+it.removed+" ?"+it.unconfirmed+" "+it.error.orEmpty()+
                            (if(it.cancelled) translate("Stopped") else "")+"\n"+it.failed.joinToString("\n"){f->f.title+" · "+f.reason}
                    }
                }},enabled=mode!=2 || plans.none{it.conflicts.isNotEmpty()}){Text(translate("Sync"))}
                if(mode==0){
                    Select(translate("Automatic sync"),listOf(translate("Daily"),translate("Weekly"),translate("Every 30 days")),days){days=it}
                    TextButton({action{source.musidSchedule(plans.first(),listOf(1u,7u,30u)[days])}}){Text(translate("Schedule additions"))}
                }
            }
        }
        if(result.isNotEmpty())Text(result)
    }
}

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
@Composable
internal fun MusidChoices(model:RufinConnection,source:SourceOwner,seed:String,initial:String,close:()->Unit){
    var uri by remember {mutableStateOf(seed)}
    var op by remember {mutableStateOf(initial)}
    var picks by remember {mutableStateOf<List<MusidPick>?>(null)}
    var error by remember {mutableStateOf("")}
    var reload by remember {mutableIntStateOf(0)}
    val scope=rememberCoroutineScope()
    LaunchedEffect(op,uri,reload){
        picks=null
        error=""
        try {picks=source.musidPicks(op,uri)}
        catch(e:CancellationException){throw e}
        catch(e:Exception){error=e.message.orEmpty()}
    }
    fun choose(kind:String,id:String){
        scope.launch{
            try{source.musidChoose(uri,kind,id);reload++}
            catch(e:CancellationException){throw e}
            catch(e:Exception){error=e.message.orEmpty()}
        }
    }
    fun play(items:List<String>){
        model.runAction {model.connectedService().playRequest {
            model.browse.library?.playDiscoveryTracks(items,QueuePlacement.Replace(0UL))
        }}
        close()
    }
    Sheet(translate(when(op){"daily"->"Daily mix";"favorites"->"Favorites";"radio"->"Track radio";"retry"->"Retry failed services";else->"Versions"}),close){
        val versions=op=="versions" || op=="match"
        if(versions){
            source.musidResolution(uri)?.let{
                Text(translate(it.service)+" · "+it.requested+" → "+it.quality+" · "+it.format+" · "+because(it.reason)+
                    if(it.preview)" · "+translate("Preview clip") else if(!it.durationKnown)" · "+translate("Unknown duration") else "")
            }
            TextButton({op="match";reload++}){Text(translate("Find matches"))}
            TextButton({op="radio"}){Text(translate("Track radio"))}
            Text(translate("Pins apply the next time this track plays."))
        }
        if(error.isNotBlank()){
            Text(error)
            TextButton({reload++}){ Text(translate("Retry")) }
        }else if(picks==null) LinearProgressIndicator()
        picks?.let{rows->
            if(rows.isEmpty()) Text(translate("No results"))
            else if(!versions) Button({play(rows.map{it.uri})}){Text(translate("Play All"))}
            rows.forEach { item->
                HorizontalDivider()
                Text(item.title, style=MaterialTheme.typography.titleSmall)
                Text(listOf(item.artist,item.album,item.source,item.format,why(item.reason)).filter{it.isNotEmpty()}.joinToString(" · "))
                TextButton({play(listOf(item.uri))}){Text(translate("Play"))}
                if(versions){
                    TextButton({choose("version",if(item.pinned)"" else item.uri)}){Text(translate(if(item.pinned)"Unpin" else "Pin version"))}
                    if(item.lyrics) TextButton({choose("lyrics",if(item.lyricsPinned)"" else item.uri)}){
                        Text(translate(if(item.lyricsPinned)"Unpin lyrics" else "Pin lyrics"))
                    }
                }else TextButton({uri=item.uri;op="versions"}){Text(translate("Versions"))}
            }
        }
    }
}

// Why a pick is in the list.
private fun why(reason:String)=when(reason){
    "original"->translate("The original")
    "cached"->translate("A download")
    "favorite"->translate("A favorite")
    "artist"->translate("Same artist")
    "unplayed"->translate("Not played yet")
    "mix"->translate("From your mix")
    else->translate("Another version")
}

// Why the service that served a stream did.
private fun because(reason:String)=when(reason){
    "LX"->translate("Custom source script")
    "original"->translate("The track's own service")
    "preference"->translate("Your playback source")
    else->translate("Another service")
}

// A service's last answer.
private fun answered(state:String)=when(state){
    "ok"->translate("Answered")
    "error"->translate("Failed")
    "timeout"->translate("Timed out")
    "unreachable"->translate("Unreachable")
    "preview"->translate("Preview clip")
    "resolve_error"->translate("Could not resolve")
    else->translate("Unknown")
}
