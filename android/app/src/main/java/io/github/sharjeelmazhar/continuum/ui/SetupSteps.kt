package io.github.sharjeelmazhar.continuum.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.fromHtml
import androidx.compose.ui.unit.dp

/** A string resource written with &lt;b&gt;…&lt;/b&gt; markup (and plain line breaks), turned into styled text. */
fun html(text: String) = AnnotatedString.fromHtml(text.replace("\n", "<br>"))

/** Numbered setup steps: a small numbered circle, then the step text (bold allowed via [html]). */
@Composable
fun SetupStepList(steps: List<String>) {
    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        steps.forEachIndexed { i, step ->
            Row(verticalAlignment = Alignment.Top) {
                Box(
                    Modifier.size(24.dp).background(MaterialTheme.colorScheme.primaryContainer, CircleShape),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        "${i + 1}",
                        style = MaterialTheme.typography.labelMedium,
                        fontWeight = FontWeight.Bold,
                        color = MaterialTheme.colorScheme.onPrimaryContainer,
                    )
                }
                Text(html(step), Modifier.padding(start = 12.dp).weight(1f), style = MaterialTheme.typography.bodyMedium)
            }
        }
    }
}

/** A tinted box for an "if this happens" note: bold [title], then [body] (both may use bold markup). */
@Composable
fun SetupNote(title: String, body: String) {
    Column(
        Modifier.fillMaxWidth()
            .background(MaterialTheme.colorScheme.surfaceContainerHighest, RoundedCornerShape(12.dp))
            .padding(12.dp),
    ) {
        Text(html(title), style = MaterialTheme.typography.labelLarge, fontWeight = FontWeight.Bold)
        Text(html(body), Modifier.padding(top = 4.dp), style = MaterialTheme.typography.bodySmall)
    }
}
