package dev.carraes.lam.items

data class Item(
    val id: String,
    val name: String?,
    val title: String,
    val body: String,
    val sourceHost: String,
    val sourceProject: String,
    val priority: PriorityDto,
    val choices: List<String>,
    val checks: List<CheckDto>,
    val recommendation: String?,
    val recommendedChoice: String?,
    val link: String,
    val status: StatusDto,
    val responseChoice: String?,
    val responseText: String?,
    val responseBy: ResponseByDto?,
    val createdAt: String,
    val resolvedAt: String?,
    val expiresAt: String?,
    val version: Long,
    val kind: ItemKindDto = ItemKindDto.REQUEST,
    val seenAt: String? = null,
    val pendingAt: String? = null,
) {
    val isFyi: Boolean get() = kind == ItemKindDto.FYI
    val canReply: Boolean get() = if (isFyi) responseText == null &&
        (status == StatusDto.OPEN || (status == StatusDto.DISMISSED && seenAt != null))
        else status == StatusDto.OPEN
    val machine: String get() = machineLabel(sourceHost)
    val origin: String get() = "$machine:$sourceProject"
    val agentDisplay: String get() = name?.takeIf(String::isNotBlank) ?: origin
}
