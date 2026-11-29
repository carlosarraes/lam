package dev.carraes.lam.items

private class Machine(val label: String, val aliases: List<String>)

private val machines = listOf(
    Machine("mbp · mondrio", listOf("mbp", "macbook pro", "carloss-macbook-pro", "carraesmb", "Carlos’s MacBook Pro")),
    Machine("mac · limit", listOf("mac", "macbook air", "carloss-macbook-air")),
    Machine("zapsign", listOf("zapsign")),
    Machine("carraes", listOf("carraes", "archlinux", "arch")),
)

// Mirrors the CLI: case, an optional `.local` and punctuation never distinguish two hosts.
private fun normalize(raw: String): String = raw.trim().lowercase().removeSuffix(".local").filter(Char::isLetterOrDigit)

/** The friendly label for a stored `source_host`; unknown or old raw hostnames display as stored. */
fun machineLabel(sourceHost: String): String {
    val key = normalize(sourceHost)
    if (key.isEmpty()) return sourceHost
    return machines.firstOrNull { machine -> machine.aliases.any { normalize(it) == key } }?.label ?: sourceHost
}
