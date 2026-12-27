package io.github.crabplay.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.plus
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.collapse
import androidx.compose.ui.semantics.expand
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import io.github.crabplay.R

/** What others have made, and their licences: the files that the build collects. */
@Composable
fun LicencesScreen(onBack: () -> Unit) {
    val assets = LocalContext.current.assets
    val read = { file: String -> assets.open("licences/$file").bufferedReader().use { unwrapped(it.readText()) } }
    val files = remember { assets.list("licences")!!.sortedWith(String.CASE_INSENSITIVE_ORDER) - NOTICE + NOTICE }
    var open by rememberSaveable { mutableStateOf<String?>(null) }
    Page(
        R.string.licences, width = 672.dp,
        navigation = { BarButton(R.drawable.ic_back, R.string.back, onBack) },
    ) { insets ->
        LazyColumn(
            contentPadding = insets + PaddingValues(start = 16.dp, top = 16.dp, end = 16.dp, bottom = 24.dp),
            verticalArrangement = Arrangement.spacedBy(ListItemDefaults.SegmentedGap),
        ) {
            itemsIndexed(files, key = { _, file -> file }) { i, file ->
                val (what, licence) =
                    if (file == NOTICE) listOf(stringResource(R.string.notices), stringResource(R.string.notices_text)) else file.removeSuffix(".txt").split(", ")
                val isOpen = file == open
                SegmentedListItem(
                    { open = file.takeUnless { isOpen } }, ListItemDefaults.segmentedShapes(i, files.size),
                    Modifier.semantics {
                        val turn = { open = file.takeUnless { isOpen }; true }
                        if (isOpen) collapse(action = turn) else expand(action = turn)
                    },
                    supportingContent = {
                        Column {
                            Text(licence)
                            if (isOpen) LicenceText(remember { read(file) }, Modifier.padding(top = 16.dp))
                        }
                    },
                    trailingContent = { Icon(painterResource(R.drawable.ic_expand), null, Modifier.rotate(if (isOpen) 180f else 0f)) },
                    colors = itemColors(),
                ) { Text(what) }
            }
        }
    }
}

@Composable
private fun LicenceText(text: String, modifier: Modifier) {
    SelectionContainer(modifier) {
        Text(text, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodySmall)
    }
}

/** Where parts of it come from. */
private const val NOTICE = "NOTICE.txt"

/** Puts lines that were broken for a wide screen together: those that are long, and not a list or a title. */
fun unwrapped(text: String) = text.trim('\n')
    .replace(Regex("""(?<=.{50}/)\n"""), "")
    .replace(Regex("""(?<=.{50}) *\n *(?!\s|[*-] |\(\w\) )"""), " ")
