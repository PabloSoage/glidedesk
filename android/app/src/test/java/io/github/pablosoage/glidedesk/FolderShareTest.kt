package io.github.pablosoage.glidedesk

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class FolderShareTest {
    @Test
    fun paths() {
        assertEquals("/storage/emulated/0", FolderShare.path("primary:"))
        assertEquals("/storage/emulated/0/Music/a:b", FolderShare.path("primary:Music/a:b"))
        assertEquals("/storage/1234-ABCD/DCIM", FolderShare.path("1234-ABCD:DCIM"))
        for (other in listOf("home:x", "../x:y", "msf", "")) assertNull(FolderShare.path(other))
    }
}
