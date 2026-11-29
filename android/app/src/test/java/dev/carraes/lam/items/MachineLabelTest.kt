package dev.carraes.lam.items

import dev.carraes.lam.items.ItemRepositoryTest.Companion.item
import org.junit.Assert.assertEquals
import org.junit.Test

class MachineLabelTest {
    @Test fun `aliases and hostnames show the friendly label`() {
        val cases = mapOf(
            "mbp" to "mbp · mondrio",
            "Carloss-MacBook-Pro.local" to "mbp · mondrio",
            "carraesmb" to "mbp · mondrio",
            "Carlos’s MacBook Pro" to "mbp · mondrio",
            "Carlos's MacBook Pro" to "mbp · mondrio",
            "mac" to "mac · limit",
            "Carloss-MacBook-Air.local" to "mac · limit",
            "zapsign" to "zapsign",
            "carraes" to "carraes",
            "archlinux" to "carraes",
        )
        cases.forEach { (host, label) -> assertEquals(host, label, machineLabel(host)) }
    }

    @Test fun `unknown hosts display as stored`() {
        assertEquals("old-box", machineLabel("old-box"))
        assertEquals("", machineLabel(""))
    }

    @Test fun `nameless items fall back to the label and project`() {
        val stored = ItemMapper.toItem(ItemMapper.toEntity(item().copy(sourceHost = "Carloss-MacBook-Pro.local", sourceProject = "lam")))
        assertEquals("mbp · mondrio:lam", stored.origin)
        assertEquals("mbp · mondrio:lam", stored.agentDisplay)
    }
}
