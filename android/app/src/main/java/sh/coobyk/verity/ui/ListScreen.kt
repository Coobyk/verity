package sh.coobyk.verity.ui

import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.addPathNodes
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import sh.coobyk.verity.data.DirectChat
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.format.DateTimeFormatter

@OptIn(ExperimentalFoundationApi::class, ExperimentalMaterial3Api::class)
@Composable
fun ListScreen(vm: AppViewModel) {
    val ui by vm.ui.collectAsStateWithLifecycle()
    val pinned by vm.pinned.collectAsStateWithLifecycle()

    val chats = remember(ui.chats, pinned) {
        ui.chats.sortedWith(
            compareByDescending<DirectChat> { pinKey(it) in pinned }
                .thenByDescending { it.lastDate }
                .thenBy { it.name.lowercase() },
        )
    }

    Column(Modifier.fillMaxSize()) {
        Row(
            Modifier
                .fillMaxWidth()
                .padding(start = 20.dp, end = 8.dp, top = 10.dp, bottom = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    "Verity",
                    color = MainText,
                    fontSize = 22.sp,
                    fontWeight = FontWeight.Bold,
                )
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Box(
                        Modifier
                            .size(7.dp)
                            .clip(CircleShape)
                            .background(if (ui.connected) OnlineGreen else ErrorRed),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(
                        if (ui.connected) "Connected" else "Offline",
                        color = if (ui.connected) DimText else ErrorRed,
                        fontSize = 13.sp,
                    )
                }
            }
            IconButton(onClick = { vm.openSettings() }) {
                Icon(
                    Icons.Filled.Settings,
                    contentDescription = "Settings",
                    tint = DimText,
                )
            }
        }
        HorizontalDivider(color = Hairline, thickness = 0.5.dp)

        val pullState = rememberPullToRefreshState()
        PullToRefreshBox(
            isRefreshing = ui.loadingChats,
            onRefresh = { vm.refresh() },
            state = pullState,
            modifier = Modifier.fillMaxSize(),
            indicator = {
                PullToRefreshDefaults.Indicator(
                    state = pullState,
                    isRefreshing = ui.loadingChats,
                    modifier = Modifier.align(Alignment.TopCenter),
                    containerColor = ComposerFill,
                    color = MainText,
                )
            },
        ) {
            LazyColumn(Modifier.fillMaxSize()) {
                if (chats.isEmpty()) {
                    item {
                        Text(
                            when {
                                !ui.connected -> "Connecting to Telegram…"
                                ui.loadingChats -> ""
                                else -> "No bot chats yet. Message Verity on Telegram " +
                                    "and it will show up here."
                            },
                            color = DimText,
                            fontSize = 14.sp,
                            modifier = Modifier.padding(horizontal = 20.dp, vertical = 16.dp),
                        )
                    }
                }
                items(chats, key = { it.chatId }) { chat ->
                    Box(Modifier.animateItem()) {
                        val key = pinKey(chat)
                        var menu by remember { mutableStateOf(false) }
                        ConversationRow(
                            title = chat.name,
                            subtitle = chat.preview.ifBlank {
                                if (chat.username.isBlank()) "" else "@${chat.username}"
                            },
                            dimmed = !chat.available,
                            avatarPath = ui.avatars[chat.userId],
                            pinned = key in pinned,
                            unread = chat.unread,
                            trailing = listTime(chat.lastDate),
                            onLongClick = { menu = true },
                            onClick = { vm.open(chat) },
                        )
                        DropdownMenu(
                            expanded = menu,
                            onDismissRequest = { menu = false },
                            modifier = Modifier.background(ComposerFill),
                        ) {
                            DropdownMenuItem(
                                text = {
                                    Text(
                                        if (key in pinned) "Unpin from top" else "Pin to top",
                                        color = MainText,
                                    )
                                },
                                onClick = {
                                    vm.togglePin(key)
                                    menu = false
                                },
                            )
                        }
                    }
                }
            }
        }
    }
}

private fun pinKey(chat: DirectChat): String = "chat:${chat.chatId}"

private fun listTime(epochSeconds: Long): String {
    if (epochSeconds <= 0L) return ""
    return try {
        val zone = ZoneId.systemDefault()
        val value = Instant.ofEpochSecond(epochSeconds).atZone(zone)
        val today = LocalDate.now(zone)
        when {
            value.toLocalDate() == today ->
                value.format(DateTimeFormatter.ofPattern("HH:mm"))
            value.toLocalDate() == today.minusDays(1) -> "Yesterday"
            value.year == today.year ->
                value.format(DateTimeFormatter.ofPattern("MMM d"))
            else -> value.format(DateTimeFormatter.ofPattern("MMM d, yyyy"))
        }
    } catch (_: Exception) {
        ""
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun ConversationRow(
    title: String,
    subtitle: String,
    dimmed: Boolean,
    onClick: () -> Unit,
    pinned: Boolean = false,
    avatarPath: String? = null,
    unread: Int = 0,
    trailing: String = "",
    onLongClick: (() -> Unit)? = null,
) {
    Row(
        Modifier
            .fillMaxWidth()
            .combinedClickable(onClick = onClick, onLongClick = onLongClick)
            .alpha(if (dimmed) 0.4f else 1f)
            .padding(start = 16.dp, end = 20.dp, top = 10.dp, bottom = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        UserAvatar(avatarPath, title, 40.dp)
        Column(Modifier.weight(1f).padding(start = 12.dp)) {
            Text(
                title,
                color = MainText,
                fontSize = 16.sp,
                fontWeight = if (unread > 0) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (subtitle.isNotBlank()) {
                Text(
                    subtitle,
                    color = if (unread > 0) MainText else DimText,
                    fontSize = 13.sp,
                    fontWeight = if (unread > 0) FontWeight.Medium else FontWeight.Normal,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (pinned) {
            Icon(
                PinIcon,
                contentDescription = "Pinned",
                tint = DimText,
                modifier = Modifier.size(15.dp).graphicsLayer { rotationZ = 45f },
            )
            Spacer(Modifier.width(6.dp))
        }
        if (trailing.isNotBlank() || unread > 0) {
            Column(horizontalAlignment = Alignment.End) {
                if (trailing.isNotBlank()) {
                    Text(
                        trailing,
                        color = DimText,
                        fontSize = 11.sp,
                        maxLines = 1,
                    )
                }
                if (unread > 0) {
                    Spacer(Modifier.height(4.dp))
                    Box(
                        Modifier
                            .clip(RoundedCornerShape(9.dp))
                            .background(MainText)
                            .padding(horizontal = 6.dp, vertical = 1.dp),
                    ) {
                        Text(
                            if (unread > 99) "99+" else unread.toString(),
                            color = VerityBlack,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                }
            }
        }
    }
    HorizontalDivider(color = Hairline, thickness = 0.5.dp)
}

@Composable
internal fun UserAvatar(
    path: String?,
    name: String,
    size: Dp,
    modifier: Modifier = Modifier,
) {
    val cached = remember(path) { path?.let { AvatarCache.get(it) } }
    val bitmap by produceState<ImageBitmap?>(cached, path) {
        if (value != null || path == null) return@produceState
        value = withContext(Dispatchers.IO) {
            runCatching { BitmapFactory.decodeFile(path)?.asImageBitmap() }
                .getOrNull()
                ?.also { AvatarCache.put(path, it) }
        }
    }
    val image = bitmap
    Box(
        modifier.size(size).clip(CircleShape).background(BubbleFill),
        contentAlignment = Alignment.Center,
    ) {
        if (image != null) {
            Image(
                image,
                contentDescription = name,
                modifier = Modifier.fillMaxSize(),
                contentScale = ContentScale.Crop,
            )
        } else {
            Text(
                name.firstOrNull()?.uppercase() ?: "?",
                color = DimText,
                fontSize = (size.value * 0.4f).sp,
                fontWeight = FontWeight.SemiBold,
            )
        }
    }
}

private object AvatarCache {
    private val cache = LruCache<String, ImageBitmap>(32)

    fun get(path: String): ImageBitmap? = cache.get(path)

    fun put(path: String, bitmap: ImageBitmap) {
        cache.put(path, bitmap)
    }
}

/** Material Symbols push_pin, viewport-normalized to 0..960. */
private val PinIcon: ImageVector by lazy {
    ImageVector.Builder(
        name = "PushPin",
        defaultWidth = 24.dp,
        defaultHeight = 24.dp,
        viewportWidth = 960f,
        viewportHeight = 960f,
    ).addPath(
        pathData = addPathNodes(
            "M640 200 v280 l68 68 q6 6 9 13.5 t3 15.5 v23" +
                " q0 17-11.5 28.5 T680 640 H520 v234" +
                " q0 17-11.5 28.5 T480 914" +
                " q-17 0-28.5-11.5 T440 874 v-234 H280" +
                " q-17 0-28.5-11.5 T240 600 v-23" +
                " q0-8 3-15.5 t9-13.5 l68-68 v-280" +
                " q-17 0-28.5-11.5 T280 160" +
                " q0-17 11.5-28.5 T320 120 h320" +
                " q17 0 28.5 11.5 T680 160" +
                " q0 17-11.5 28.5 T640 200 Z" +
                " M354 560 h252 l-46-46 v-314 H400 v314 l-46 46 Z" +
                " m126 0 Z",
        ),
        fill = SolidColor(Color.Black),
    ).build()
}
