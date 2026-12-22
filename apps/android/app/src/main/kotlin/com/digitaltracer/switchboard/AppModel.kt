package com.digitaltracer.switchboard

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.provider.Settings
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.digitaltracer.switchboard.api.models.AgentView
import com.digitaltracer.switchboard.api.models.EndedAgent
import com.digitaltracer.switchboard.api.models.SpaceView
import com.digitaltracer.switchboard.api.models.Meta
import com.digitaltracer.switchboard.api.models.Project
import com.digitaltracer.switchboard.api.models.Session
import com.digitaltracer.switchboard.api.models.TargetView
import com.digitaltracer.switchboard.api.models.Machine
import com.digitaltracer.switchboard.core.AgentSpace
import com.digitaltracer.switchboard.core.DeviceKeys
import com.digitaltracer.switchboard.core.Hub
import com.digitaltracer.switchboard.core.HubError
import com.digitaltracer.switchboard.core.HerdrSession
import com.digitaltracer.switchboard.core.spaceId
import com.digitaltracer.switchboard.core.TileLines
import com.digitaltracer.switchboard.core.KeyRole
import com.digitaltracer.switchboard.core.Pairing
import com.digitaltracer.switchboard.core.PairingLink
import com.digitaltracer.switchboard.core.PushTarget
import com.digitaltracer.switchboard.core.isNamed
import java.net.URI
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.MapSerializer
import kotlinx.serialization.builtins.serializer
import kotlinx.serialization.json.Json

/** Where the home screen has navigated to; the stack is kept here so it survives rotation. */
sealed interface Route {
    data class SessionPage(val id: String) : Route
    data class AgentPage(val machine: String, val name: String) : Route
    data class Space(val key: AgentSpace.Key) : Route
    data class MachinePage(val machine: String) : Route
    /** A changed file's diff; [paths] lets the page step through them all. */
    data class Diff(val sessionId: String, val paths: List<String>, val index: Int) : Route
    data object ShipSettings : Route
    data object Machines : Route
    data object Settings : Route
    /** The dialog on an agent's screen, as its own page. [meta]: `Claude Code · mac`. */
    data class Decision(val machine: String, val agent: String, val label: String, val meta: String?) : Route
}

/** The app's state: the pairing, the live session list and what the user is doing. */
class AppModel(context: Context, val keys: DeviceKeys) {
    sealed interface Phase {
        data object Unpaired : Phase
        /** Waiting for the admin to confirm the fingerprint in the terminal. */
        data class Confirming(val fingerprint: String) : Phase
        data object Paired : Phase
    }

    @Serializable
    data class Said(val text: String, val at: Long)

    private val prefs = context.getSharedPreferences("switchboard", Context.MODE_PRIVATE)
    private val appContext: Context = context.applicationContext
    val voiceKey = VoiceKey(prefs)
    private val scope = MainScope()
    private var pairJob: Job? = null
    private var pollJob: Job? = null

    /** The hub compares this with its oldest supported build. */
    val build: Int = context.packageManager.getPackageInfo(context.packageName, 0).longVersionCode.toInt()

    /** What the hub lists this phone as, until the user changes it. */
    val defaultName: String = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL

    var phase by mutableStateOf<Phase>(Phase.Unpaired)
        private set
    var pairing by mutableStateOf<Pairing?>(null)
        private set
    var hub by mutableStateOf<Hub?>(null)
        private set
    var pairingError by mutableStateOf<String?>(null)

    /** A short notice over every screen, such as why a notification opened nothing new. */
    var banner by mutableStateOf<String?>(null)
    var sessions by mutableStateOf<List<Session>>(emptyList())
        private set
    var connected by mutableStateOf(false)
        private set
    /** A request has failed since the last answer; until then, not yet connected is "connecting". */
    var unreachable by mutableStateOf(false)
        private set
    private var sessionsLoaded by mutableStateOf(false)
    private var agentsLoaded by mutableStateOf(false)
    /** The first session list and agent list have both arrived; until then home shows placeholders. */
    val loaded: Boolean get() = sessionsLoaded && agentsLoaded
    /** A poll is on its way while not connected, for Try again. */
    var trying by mutableStateOf(false)
        private set
    /** Why the last poll failed, while [unreachable]. */
    var reach by mutableStateOf(HubError.Reach.Unknown)
        private set
    /** Whether this phone reaches its hub through the relay. */
    val viaRelay: Boolean get() = pairing?.relay != null
    val relayHost: String? get() = pairing?.relay?.relayUrl?.let { runCatching { URI(it).host }.getOrNull() }
    var meta by mutableStateOf<Meta?>(null)
        private set

    /** Herdr agents Switchboard didn't start, refreshed while a list is on screen. */
    var agents by mutableStateOf<List<AgentView>>(emptyList())
        private set
    /** Those that ended in the last day. */
    var ended by mutableStateOf<List<EndedAgent>>(emptyList())

    /** The Herdr app's spaces, those with no agent too. */
    var openSpaces by mutableStateOf<List<SpaceView>>(emptyList())
        private set

    /** What agents did while this phone was away, until "Mark all read". */
    var away by mutableStateOf<com.digitaltracer.switchboard.api.models.Activity?>(null)
        private set
    /** The opt-in summary of [away]; on failure the facts stay. */
    var awaySummary by mutableStateOf<String?>(null)
        private set

    /** On coming back: anything since the app was last open, if that was a while ago. */
    fun loadAway() {
        val hub = hub ?: return
        val last = prefs.getLong(LAST_OPENED, 0)
        val since = away?.since ?: last.takeIf { it > 0 && System.currentTimeMillis() - it >= com.digitaltracer.switchboard.core.AwayDigest.MIN_AWAY_MS } ?: return
        scope.launch {
            val a = runCatching { hub.activity(since) }.getOrNull() ?: return@launch
            away = a.takeIf { it.agents.isNotEmpty() }
            if (away?.summaryOn == true) runCatching { hub.activitySummary(since) }.onSuccess { awaySummary = it }
        }
    }

    fun markAwaySeen() {
        away = null
        awaySummary = null
        prefs.edit().putLong(LAST_OPENED, System.currentTimeMillis()).apply()
    }

    fun awayFor(machine: String, agent: String?, session: String?) =
        away?.agents?.firstOrNull { (it.sessionId != null && it.sessionId == session) || (it.machineId == machine && it.agent == agent) }

    /** The ship buttons kept on the hub, shared by every paired phone. */
    var shipButtons by mutableStateOf<com.digitaltracer.switchboard.api.models.ShipButtons?>(null)
    /** The ship skill last sent to each target, by [saidKey], to tell how it went. */
    var lastShip by mutableStateOf<Map<String, SentShip>>(emptyMap())

    data class SentShip(val button: com.digitaltracer.switchboard.core.ShipButton, val at: Long)

    val pictures = Pictures()

    suspend fun loadShipButtons() {
        val hub = hub ?: return
        runCatching { hub.shipButtons() }.onSuccess { shipButtons = it }
    }
    /** Home tiles' last lines, when the hub has them. */
    var tileLines by mutableStateOf<TileLines?>(null)
        private set
    var projects by mutableStateOf<List<Project>>(emptyList())
        private set
    var machines by mutableStateOf<List<Machine>>(emptyList())
        private set

    /**
     * Bumped each time the app comes back to the foreground; screens restart their polls on it,
     * since a long-poll begun before the phone slept may be on a dead connection.
     */
    var wakes by mutableStateOf(0)
        private set

    /** False until an activity is shown and while the app isn't in the foreground; nothing polls then. */
    var foreground by mutableStateOf(false)
        private set

    /** What this phone last said to each session or agent. Kept on the phone only: the hub doesn't store prompts. */
    var said by mutableStateOf<Map<String, Said>>(emptyMap())
        private set

    /** Where text that names no project goes. */
    var current by mutableStateOf<TargetView?>(null)

    data class Sent(val target: TargetView?, val text: String, val started: Boolean, val at: Long)

    /** The last message sent from the home screen's voice or keyboard, shown there for a while. */
    var lastSent by mutableStateOf<Sent?>(null)

    class Awaiting(val target: TargetView, val status: String, val at: Long)

    /** Messages just sent to an idle or done agent, by [saidKey], shown as "Sent" until its status moves. */
    var awaiting by mutableStateOf<Map<String, Awaiting>>(emptyMap())
        private set

    enum class Appearance(val label: String) { System("System"), Light("Light"), Dark("Dark") }

    /** Light, dark or the phone's own setting; kept when the hub is forgotten. */
    var appearance by mutableStateOf(
        prefs.getString(APPEARANCE, null)?.let { v -> Appearance.entries.firstOrNull { it.name == v } } ?: Appearance.System,
    )
        private set

    fun chooseAppearance(a: Appearance) {
        appearance = a
        prefs.edit().putString(APPEARANCE, a.name).apply()
    }

    /** A pairing link opened from outside the app, for the pairing screen to pick up. */
    var openedLink by mutableStateOf<String?>(null)

    val path = mutableStateListOf<Route>()

    /** Home's tab, kept while a page is open on top of it. */
    var homeTab by mutableStateOf(HomeTab.Now)

    fun pop() {
        if (path.isNotEmpty()) path.removeAt(path.lastIndex)
    }

    /** Reads the agent list again without the caller waiting for it. */
    fun refreshAgentsSoon() {
        scope.launch { refreshAgents() }
    }

    /** Swaps the page on top for the same thing under its new name. */
    fun replaceTop(route: Route) {
        if (path.isNotEmpty()) path[path.lastIndex] = route else path.add(route)
    }

    /** An agent Switchboard didn't start goes by a new name: what this phone keeps under the old one follows it. */
    fun renamedAgent(machine: String, old: String, new: String) {
        val (was, now) = "agent:$machine/$old" to "agent:$machine/$new"
        said[was]?.let {
            said = said - was + (now to it)
            prefs.edit().putString(SAID, Json.encodeToString(saidSerializer, said)).apply()
        }
        current?.let { c -> if (c.sessionId == null && c.machineId == machine && c.agent == old) current = com.digitaltracer.switchboard.core.agentTarget(machine, new) }
    }

    /** A session goes by a new label: text that names nothing still goes to it. */
    fun renamedSession(s: com.digitaltracer.switchboard.api.models.Session) {
        if (current?.sessionId == s.id) current = com.digitaltracer.switchboard.core.sessionTarget(s)
    }

    /** Renames from a list's long-press. A session's new label arrives with the next session list. */
    suspend fun rename(agent: HerdrSession.Agent, name: String, requestId: String) {
        val hub = hub ?: return
        when (agent) {
            is HerdrSession.Agent.Task -> hub.renameSession(agent.session.id, name)
            is HerdrSession.Agent.Live -> {
                val listed = hub.renameAgent(agent.agent.machineId, agent.agent.name, name, requestId)
                renamedAgent(agent.agent.machineId, agent.agent.name, listed)
                refreshAgents()
            }
            is HerdrSession.Agent.Ended -> {}
        }
    }

    suspend fun rename(space: AgentSpace, name: String, requestId: String) {
        val hub = hub ?: return
        val id = space.spaceId ?: return
        hub.renameSpace(space.key.machine, space.key.session, id, name, requestId)
        refreshAgents()
    }

    /** What the back button is called: where it goes. */
    val backLabel: String
        get() = when (val under = path.getOrNull(path.size - 2)) {
            null -> "Back to Home"
            is Route.SessionPage -> "Back to ${sessions.firstOrNull { it.id == under.id }?.label ?: "the session"}"
            is Route.AgentPage -> "Back to ${under.name}"
            is Route.Space -> "Back to ${under.key.space ?: under.key.session}"
            is Route.MachinePage -> "Back to ${under.machine}"
            Route.Machines -> "Back to machines"
            Route.Settings -> "Back to settings"
            is Route.Decision -> "Back to the question"
            is Route.Diff -> "Back to the diff"
            Route.ShipSettings -> "Back to ship actions"
        }

    init {
        prefs.getString(SAID, null)?.let { said = runCatching { Json.decodeFromString(saidSerializer, it) }.getOrDefault(emptyMap()) }
        prefs.getString(PAIRING, null)
            ?.let { runCatching { Json.decodeFromString(Pairing.serializer(), it) }.getOrNull() }
            ?.let(::use)
    }

    private fun use(p: Pairing) {
        pairing = p
        hub = Hub.paired(p, keys, build)
        phase = Phase.Paired
        // A process started for a push loads the pairing too, with nothing on screen.
        if (foreground) startPolling()
        sendPushToken()
    }

    // Pairing.

    /** Checks the link's hub, claims the code with fresh keys, then waits for the admin's yes. */
    fun pair(link: PairingLink, name: String) {
        pairingError = null
        pairJob = scope.launch {
            val open = Hub.forLink(link, keys, build)
            try {
                val meta = open.meta()
                if (meta.hubId != link.hubId) {
                    pairingError = "This code is for a different hub than the one at ${host(link.hubUrl)}."
                    return@launch
                }
                if (meta.minClientBuild > build) {
                    pairingError = "This hub needs a newer version of the app."
                    return@launch
                }
                withContext(Dispatchers.Default) {
                    keys.reset()
                    KeyRole.entries.forEach(keys::publicKey)
                }
                val claimed = open.claim(link.code, name, build)
                // The hub's fingerprint must be the one our own keys give, or someone swapped them.
                if (open.localFingerprint(claimed.hubId) != claimed.fingerprint) {
                    pairingError = "The hub reported keys that aren't this phone's. Don't pair; tell the admin."
                    return@launch
                }
                phase = Phase.Confirming(claimed.fingerprint)
                var state = claimed.state
                // The code lives ten minutes; Cancel ends the wait sooner.
                val deadline = System.currentTimeMillis() + 600_000
                while (state == "pending" && System.currentTimeMillis() < deadline) {
                    state = open.pairState(claimed.deviceId)
                }
                if (state == "pending") state = "not confirmed in time"
                if (state != "active") {
                    phase = Phase.Unpaired
                    pairingError = "Pairing was $state at the hub. Ask for a new code."
                    return@launch
                }
                val p = Pairing(link.hubUrl, claimed.hubId, claimed.deviceId, name, link.relay)
                prefs.edit().putString(PAIRING, Json.encodeToString(Pairing.serializer(), p)).apply()
                use(p)
            } catch (e: CancellationException) {
                phase = Phase.Unpaired
                throw e
            } catch (e: Exception) {
                phase = Phase.Unpaired
                pairingError = e.message ?: e.javaClass.simpleName
            }
        }
    }

    fun cancelPairing() {
        pairJob?.cancel()
    }

    /** Forgets the hub and this phone's keys. The hub keeps the device until it's revoked. */
    fun forget() {
        pollJob?.cancel()
        hub?.let { h -> scope.launch { runCatching { h.clearLive() } } }
        LiveNotification.cancel(appContext)
        prefs.edit().remove(PAIRING).remove(SAID).apply()
        runCatching { keys.reset() }
        voiceKey.remove()
        said = emptyMap()
        pairing = null
        hub = null
        sessions = emptyList()
        agents = emptyList()
        ended = emptyList()
        openSpaces = emptyList()
        pictures.reset()
        projects = emptyList()
        machines = emptyList()
        meta = null
        connected = false
        unreachable = false
        sessionsLoaded = false
        agentsLoaded = false
        current = null
        lastSent = null
        awaiting = emptyMap()
        path.clear()
        phase = Phase.Unpaired
    }

    /** The app is in the foreground again: restart every poll. */
    fun becameActive() {
        foreground = true
        if (phase != Phase.Paired) return
        wakes++
        startPolling()
        loadAway()
    }

    /** This phone's FCM token, sent to the hub whenever it changes or the phone pairs. */
    private var pushToken: String? = prefs.getString(PUSH_TOKEN, null)

    fun registerPush(token: String) {
        pushToken = token
        prefs.edit().putString(PUSH_TOKEN, token).apply()
        sendPushToken()
    }

    private fun sendPushToken() {
        val (hub, token) = (hub ?: return) to (pushToken ?: return)
        scope.launch {
            runCatching { hub.setFcmToken(token) }
            runCatching { hub.setLive(liveMode) }
        }
    }

    /** When the ongoing notification shows; kept on the hub with this phone's registration. */
    var liveMode by mutableStateOf(com.digitaltracer.switchboard.core.LiveShowMode.of(prefs.getString(LIVE_MODE, null)))
        private set

    fun chooseLiveMode(mode: com.digitaltracer.switchboard.core.LiveShowMode) {
        liveMode = mode
        prefs.edit().putString(LIVE_MODE, mode.wire).apply()
        val hub = hub ?: return
        scope.launch {
            runCatching { hub.setLive(mode) }
            refreshLive()
        }
    }

    /**
     * Fetches the board and redraws the ongoing notification. From a push, [wait] blocks this
     * (background) thread up to a few seconds, since the process may stop once it returns.
     */
    fun refreshLive(wait: Boolean = false) {
        val hub = hub ?: return
        val job = scope.launch {
            runCatching { hub.live() }.onSuccess { board ->
                val now = System.currentTimeMillis()
                val quietSince = if (board.isQuiet) prefs.getLong(LIVE_QUIET, 0).takeIf { it > 0 } ?: now.also { prefs.edit().putLong(LIVE_QUIET, it).apply() }
                    else null.also { prefs.edit().remove(LIVE_QUIET).apply() }
                when (liveMode.decide(board, LiveNotification.showing(appContext), quietSince, now)) {
                    com.digitaltracer.switchboard.core.LiveShowMode.Step.Show -> LiveNotification.show(appContext, board)
                    com.digitaltracer.switchboard.core.LiveShowMode.Step.End -> LiveNotification.cancel(appContext)
                    com.digitaltracer.switchboard.core.LiveShowMode.Step.None -> {}
                }
            }
        }
        if (wait) runBlocking { withTimeoutOrNull(8_000) { job.join() } }
    }

    /**
     * A tapped notification. A `waiting` one opens its agent only while that agent still waits
     * there, so an expired or replaced one never leads anywhere; the others open their session.
     */
    fun openPush(t: PushTarget) {
        scope.launch {
            val hub = hub ?: return@launch
            val route = when {
                t.attentionId != null -> {
                    val a = runCatching { hub.attention(t.attentionId!!) }.getOrNull()
                    if (a == null) {
                        banner = "Couldn't reach the hub to open that notification. Try again in a moment."
                        t.sessionId?.let { Route.SessionPage(it) } ?: return@launch
                    } else if (a.sessionId == null && a.sameAgent == false) {
                        // Its name may belong to another agent by now; that one isn't opened in its place.
                        banner = "The agent that asked has ended, so there's nothing to open."
                        return@launch
                    } else {
                        when (a.state) {
                            "open" -> {}
                            "answered" -> banner = "That question was already answered."
                            "expired" -> banner = "That question expired. Here's the agent now."
                            else -> banner = "The agent has moved on from that question. Here it is now."
                        }
                        a.sessionId?.let { Route.SessionPage(it) } ?: Route.AgentPage(a.machineId, a.agent)
                    }
                }
                t.sessionId != null -> Route.SessionPage(t.sessionId!!)
                else -> return@launch
            }
            path.clear()
            path.add(route)
        }
    }

    /** Nothing polls while the app isn't on screen; push tells it when an agent needs it. */
    fun wentToBackground() {
        foreground = false
        pollJob?.cancel()
        prefs.edit().putLong(LAST_OPENED, System.currentTimeMillis()).apply()
    }

    /** Remembers a message this phone sent, for the session page and the home screen. */
    fun record(sent: String, to: TargetView?, started: Boolean) {
        lastSent = Sent(to, sent, started, System.currentTimeMillis())
        if (to == null) return
        val next = said + (saidKey(to) to Said(sent, System.currentTimeMillis()))
        said = if (next.size > MAX_SAID) next - next.minBy { it.value.at }.key else next
        prefs.edit().putString(SAID, Json.encodeToString(saidSerializer, said)).apply()
        val status = agentStatus(to)
        if (status == "idle" || status == "done") {
            val key = saidKey(to)
            val entry = Awaiting(to, status, System.currentTimeMillis())
            awaiting = awaiting + (key to entry)
            scope.launch { watch(key, entry) }
        }
    }

    private fun agentStatus(t: TargetView): String? =
        if (t.sessionId != null) sessions.firstOrNull { it.id == t.sessionId }?.agentStatus
        else agents.firstOrNull { it.machineId == t.machineId && it.name == (t.agent ?: t.label) }?.agentStatus

    /** Re-reads agents often while a message waits, since only sessions are long-polled; gives up after 15 s. */
    private suspend fun watch(key: String, entry: Awaiting) {
        while (foreground && System.currentTimeMillis() < entry.at + AWAIT_MS && awaiting[key] === entry) {
            if (entry.target.sessionId == null) refreshAgents()
            delay(1_500)
        }
        if (awaiting[key] === entry) awaiting = awaiting - key
    }

    /** Drops waits whose agent has moved on from the status it had when the message went. */
    private fun settleAwaiting() {
        awaiting = awaiting.filterValues { agentStatus(it.target)?.let { s -> s == it.status } ?: true }
    }

    /** Names the speech recognizer should expect: projects, sessions and agents, as written and as spoken. */
    val vocabulary: List<String>
        get() {
            val names = mutableListOf("Switchboard", "Herdr", "Claude", "Codex", "worktree")
            projects.forEach { names += listOf(it.id) + it.aliases }
            sessions.forEach { names += listOfNotNull(it.label, it.branch) }
            agents.filter { it.isNamed }.forEach { names += it.name.substringAfterLast('/') }
            val seen = mutableSetOf<String>()
            return names.flatMap { listOf(it, it.replace(Regex("[-_/]+"), " ")) }.filter { seen.add(it.lowercase()) }.take(100)
        }

    /** With [activity], also each agent's last line, for home's tiles. */
    suspend fun refreshAgents(activity: Boolean = false) {
        val hub = hub ?: return
        if (activity) runCatching { hub.machines() }.onSuccess { machines = it }
        runCatching { hub.agents(activity) }.onSuccess {
            agents = it.agents
            ended = it.ended.orEmpty()
            openSpaces = it.spaces.orEmpty()
            agentsLoaded = true
            if (activity) tileLines = TileLines.of(it)
            settleAwaiting()
        }
    }

    /** Every space with its agents, the Herdr app's and the Herdr terminal's alike. */
    fun spaces(machine: String? = null, since: Long?): List<AgentSpace> = AgentSpace.group(sessions, agents, ended, openSpaces, machine, since)

    // The session list, long-polled: the hub answers when something newer than our revision exists.

    fun startPolling() {
        pollJob?.cancel()
        pollJob = scope.launch {
            var revision: Long? = null
            while (isActive) {
                val hub = hub ?: return@launch
                if (!connected) trying = true
                try {
                    if (meta == null) meta = hub.meta()
                    if (projects.isEmpty()) runCatching { hub.projects() }.onSuccess { projects = it }
                    if (machines.isEmpty()) runCatching { hub.machines() }.onSuccess { machines = it }
                    if (shipButtons == null) loadShipButtons()
                    if (pictures.on == null) pictures.load(hub)
                    val list = hub.sessions(after = revision)
                    sessions = list.sessions
                    refreshLive()
                    settleAwaiting()
                    revision = list.revision
                    connected = true
                    unreachable = false
                    trying = false
                    sessionsLoaded = true
                    if (!agentsLoaded) launch { refreshAgents(activity = true) }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    connected = false
                    unreachable = true
                    trying = false
                    reach = if (!online()) HubError.Reach.Offline else (e as? HubError.Unreachable)?.reach ?: HubError.Reach.Unknown
                    if (handleRevoked(e)) return@launch
                    delay(3_000)
                }
            }
        }
    }

    private fun online(): Boolean {
        val cm = appContext.getSystemService(ConnectivityManager::class.java) ?: return true
        val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return false
        return caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
    }

    /** A refused token refresh means the hub no longer knows this device. */
    fun handleRevoked(e: Exception): Boolean {
        if ((e as? HubError)?.code != "unknown_device") return false
        forget()
        pairingError = "This phone was revoked at the hub. Pair it again."
        return true
    }

    private fun host(url: String) = runCatching { URI(url).host }.getOrNull() ?: "that address"

    companion object {
        private const val PAIRING = "pairing"
        private const val LAST_OPENED = "lastOpened"
        private const val LIVE_MODE = "liveMode"
        private const val LIVE_QUIET = "liveQuietSince"
        private const val SAID = "said"
        private const val APPEARANCE = "appearance"
        private const val PUSH_TOKEN = "push_token"
        private const val MAX_SAID = 50
        private const val AWAIT_MS = 15_000L
        private val saidSerializer = MapSerializer(String.serializer(), Said.serializer())

        fun saidKey(t: TargetView) = t.sessionId ?: "agent:${t.machineId}/${t.agent ?: t.label}"
    }
}
