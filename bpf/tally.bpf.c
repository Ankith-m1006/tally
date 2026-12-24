// SPDX-License-Identifier: GPL-2.0
// Tally: count every byte a virtax machine sends and receives, on its tap.
//
// tally_sent runs on the tap's TCX ingress (frames the guest wrote = sent).
// tally_recv runs on the tap's TCX egress  (frames written to the guest = received).
// Both add skb->len and 1 packet per skb to a per-CPU hash keyed by ifindex,
// never touch the packet, and always return TCX_NEXT so virtax's own
// programs run exactly as before.
#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>

#define TCX_NEXT (-1)

struct counts {
	__u64 bytes;
	__u64 packets;
};

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_HASH);
	__uint(max_entries, 4096);
	__type(key, __u32);
	__type(value, struct counts);
	__uint(pinning, LIBBPF_PIN_BY_NAME);
} TALLY_SENT SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_HASH);
	__uint(max_entries, 4096);
	__type(key, __u32);
	__type(value, struct counts);
	__uint(pinning, LIBBPF_PIN_BY_NAME);
} TALLY_RECV SEC(".maps");

static __always_inline void add(void *map, struct __sk_buff *skb)
{
	__u32 key = skb->ifindex;
	struct counts *c = bpf_map_lookup_elem(map, &key);

	if (!c) {
		// tallyd creates the entry when it attaches; this is only a fallback.
		struct counts zero = {};

		bpf_map_update_elem(map, &key, &zero, BPF_NOEXIST);
		c = bpf_map_lookup_elem(map, &key);
		if (!c)
			return;
	}
	// Per-CPU value: no other CPU writes this slot, so plain adds are exact.
	c->bytes += skb->len;
	c->packets += 1;
}

SEC("classifier")
int tally_sent(struct __sk_buff *skb)
{
	add(&TALLY_SENT, skb);
	return TCX_NEXT;
}

SEC("classifier")
int tally_recv(struct __sk_buff *skb)
{
	add(&TALLY_RECV, skb);
	return TCX_NEXT;
}

char LICENSE[] SEC("license") = "GPL";
