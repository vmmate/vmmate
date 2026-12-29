// Loop budget across group barriers (tests/budget.rs): a divergent loop (thread i runs i
// iterations) before a work-queue loop that holds group barriers and leaves when the queue is
// drained, the shape of UE5's persistent-thread culling. The queue loop spends the group-uniform
// counter (vmm_spin_g), so every thread leaves it at the same head; the divergent loops, the one
// nested in the queue loop included, keep the per-thread counter.
globallycoherent RWByteAddressBuffer Queue : register(u0);
RWByteAddressBuffer Out : register(u1);
groupshared uint Item;

[numthreads(64, 1, 1)]
void main(uint3 gtid : SV_GroupThreadID)
{
    uint acc = 0;
    [loop] for (uint k = 0; k < gtid.x; k++)
        acc += Out.Load(k * 4);
    [loop] while (true) {
        if (gtid.x == 0)
            Queue.InterlockedAdd(0, 1, Item);
        GroupMemoryBarrierWithGroupSync();
        uint item = Item;
        if (item >= 1024)
            break;
        [loop] for (uint j = 0; j < item % 7 + gtid.x % 3; j++)
            acc += j;
        GroupMemoryBarrierWithGroupSync();
    }
    Out.Store(256 + gtid.x * 4, acc);
}
