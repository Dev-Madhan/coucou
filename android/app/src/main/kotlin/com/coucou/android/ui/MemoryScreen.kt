package com.coucou.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.coucou.android.R
import com.coucou.android.app.AppModel
import com.coucou.android.core.IconKind
import com.coucou.android.core.MemoryFlow
import com.coucou.android.core.MemoryProblem
import com.coucou.android.core.MemoryState
import com.coucou.android.core.Spacing
import com.coucou.android.core.TypeScale
import com.coucou.android.link.MemoryItem
import com.coucou.android.link.Protocol

/** The row on Home that opens the search; shown only while the computer offers `memory`. */
@Composable
fun MemoryRow(onClick: () -> Unit) {
    Panel {
        ListRow(
            stringResource(R.string.memory_title),
            hint = stringResource(R.string.memory_row_hint),
            leading = { CoucouIcon(IconKind.SEARCH, tint = tokens().accent.c(), size = 18.dp) },
            onClick = onClick,
            trailing = { CoucouIcon(IconKind.CHEVRON, tint = tokens().textFaint.c(), size = 18.dp) },
        )
    }
}

/**
 * "Search my memory": a few words are sent to the computer, which searches its own memory and sends back short results. The words and
 * the results live in this screen only: they are not saved, not logged and go when the screen closes. The screen is hidden from
 * screenshots (core/SecureScreens.kt) and says plainly that the memory stays on the computer.
 */
@Composable
fun MemoryScreen(model: AppModel, onBack: () -> Unit) {
    val t = tokens()
    // Plain remember, not the saved-state variant: what was typed is not put in the saved instance state.
    var query by remember { mutableStateOf("") }
    // Whatever closes the screen, the results are forgotten.
    DisposableEffect(Unit) { onDispose { model.memoryClear() } }
    val state = model.memoryState
    val connected = model.linkState == com.coucou.android.link.LinkState.CONNECTED
    val can = MemoryFlow.canSearch(connected, model.memoryOffered, query, state)
    fun search() { if (can) model.memorySearch(query) }

    LazyColumn(
        Modifier.fillMaxSize().background(t.bg.c()).padding(horizontal = Gutter),
        contentPadding = PaddingValues(top = 4.dp, bottom = BarClearance),
        verticalArrangement = Arrangement.spacedBy(Gap),
    ) {
        item { ScreenTitle(stringResource(R.string.memory_title), onBack) }
        item {
            Panel {
                Column(
                    Modifier.fillMaxWidth().padding(Spacing.INSIDE.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    CoucouTextField(
                        value = query,
                        onValueChange = { query = it.take(Protocol.MEMORY_QUERY_MAX) },
                        placeholder = stringResource(R.string.memory_field_hint),
                        leading = IconKind.SEARCH,
                        singleLine = true,
                        clearable = true,
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                        keyboardActions = KeyboardActions(onSearch = { search() }),
                    )
                    PillButton(
                        stringResource(if (state is MemoryState.Searching) R.string.memory_searching else R.string.memory_search),
                        { search() },
                        Modifier.fillMaxWidth(),
                        PillKind.PRIMARY,
                        enabled = can,
                    )
                    // Said every time, in plain words, before and after any result.
                    Text(stringResource(R.string.memory_privacy), style = TypeScale.SECONDARY.style(t.textDim.c()))
                }
            }
        }
        when (state) {
            MemoryState.Idle -> item {
                StateCard(
                    icon = IconKind.SEARCH,
                    title = stringResource(if (connected) R.string.memory_empty else R.string.launch_not_connected),
                )
            }
            is MemoryState.Searching -> item {
                StateCard(
                    icon = IconKind.CLOCK,
                    title = stringResource(R.string.memory_searching),
                    tint = t.accent.c(),
                )
            }
            is MemoryState.Failed -> item {
                val text = when (state.problem) {
                    MemoryProblem.COMPUTER_ERROR -> stringResource(R.string.memory_error)
                    MemoryProblem.NO_ANSWER -> stringResource(R.string.memory_no_answer)
                    MemoryProblem.NOT_SENT -> stringResource(R.string.launch_not_connected)
                }
                StateCard(
                    icon = IconKind.INFO,
                    title = text,
                    body = state.detail,
                    tint = t.danger.c(),
                    actionLabel = if (can) stringResource(R.string.memory_search) else null,
                    onAction = if (can) ({ search() }) else null,
                )
            }
            is MemoryState.Results ->
                if (state.items.isEmpty()) {
                    item { StateCard(icon = IconKind.SEARCH, title = stringResource(R.string.memory_none)) }
                } else {
                    items(state.items) { ResultCard(it) }
                }
        }
        item { Spacer(Modifier.height(Gutter)) }
    }
}

/** One result: title, snippet, then source/date chips. TalkBack reads it as one sentence. */
@Composable
private fun ResultCard(item: MemoryItem) {
    val t = tokens()
    val spoken = MemoryFlow.spoken(item)
    Panel(Modifier.semantics(mergeDescendants = true) { contentDescription = spoken }) {
        Column(Modifier.fillMaxWidth().padding(Spacing.INSIDE.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            if (item.title.isNotEmpty()) Text(item.title, style = TypeScale.HEADLINE.style(t.text.c()), maxLines = 2, overflow = TextOverflow.Ellipsis)
            if (item.snippet.isNotEmpty()) Text(item.snippet, style = TypeScale.BODY.style(t.text.c()), maxLines = 6, overflow = TextOverflow.Ellipsis)
            if (item.source.isNotBlank() || item.date.isNotBlank()) {
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    if (item.source.isNotBlank()) Chip(item.source)
                    if (item.date.isNotBlank()) Chip(item.date)
                }
            }
        }
    }
}
