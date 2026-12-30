#pragma once
#include "kmt-execution.h"

#include "shader-tokens.h"
static const auto &vertex = shader_tokens::fullscreen;

static const auto &pixel = shader_tokens::load_zero;

class Sampling
{
    UINT context;
    D3DKMT_HANDLE allocations[5] = {};
    ResourceDescription buffers[5] = {};
    static constexpr UINT types[4] = {0, 2, 6, 10};

  public:
    void draw(Device &device, UINT source, UINT destination, UINT width,
              UINT height)
    {
        context = device.native_context();
        D3DDDI_ALLOCATIONINFO2 info[5] = {};
        for (UINT i = 0; i < ARRAYSIZE(buffers); i++) {
            buffers[i] = {{1, 4096, 0, 0, 0, 0, 0, 0},
                          UINT_MAX,
                          UINT_MAX,
                          1 << 20,
                          37,
                          1,
                          4096,
                          1,
                          1,
                          0,
                          0};
            info[i].pPrivateDriverData = &buffers[i];
            info[i].PrivateDriverDataSize = sizeof(buffers[i]);
        }
        D3DKMT_CREATEALLOCATION create = {};
        create.hDevice = device.device;
        create.NumAllocations = ARRAYSIZE(info);
        create.pAllocationInfo2 = info;
        status("create-sampling-buffers", KMT(CreateAllocation2)(&create));
        for (UINT i = 0; i < ARRAYSIZE(info); i++) {
            allocations[i] = info[i].hAllocation;
        }
        D3DKMT_LOCK2 lock = {};
        lock.hDevice = device.device;
        lock.hAllocation = allocations[4];
        status("lock-shaders", KMT(Lock2)(&lock));
        auto *bytes = static_cast<unsigned char *>(lock.pData);
        memcpy(bytes, vertex, sizeof(vertex));
        memcpy(bytes + 1024, pixel, sizeof(pixel));
        D3DKMT_UNLOCK2 unlock = {device.device, allocations[4]};
        status("unlock-shaders", KMT(Unlock2)(&unlock));
        D3DDDI_MAKERESIDENT resident = {};
        resident.hPagingQueue = device.queue;
        resident.NumAllocations = ARRAYSIZE(allocations);
        resident.AllocationList = allocations;
        status("resident-sampling-buffers", KMT(MakeResident)(&resident));
        wait_cpu(device.device, device.paging, resident.PagingFenceValue);
        float fw = static_cast<float>(width), fh = static_cast<float>(height);
        UINT wb, hb;
        memcpy(&wb, &fw, sizeof(wb));
        memcpy(&hb, &fh, sizeof(hb));
        const UINT commands[] = {
            1207,
            16,
            context,
            buffers[0].mob,
            types[0],
            0,
            1207,
            16,
            context,
            buffers[1].mob,
            types[1],
            0,
            1207,
            16,
            context,
            buffers[2].mob,
            types[2],
            0,
            1207,
            16,
            context,
            buffers[3].mob,
            types[3],
            0,
            1187,
            28,
            0,
            destination,
            2,
            3,
            0,
            0,
            1,
            1185,
            32,
            0,
            source,
            2,
            3,
            0,
            0,
            1,
            1,
            1201,
            12,
            0,
            1,
            sizeof(vertex),
            1203,
            16,
            context,
            0,
            buffers[4].mob,
            0,
            1201,
            12,
            1,
            2,
            sizeof(pixel),
            1203,
            16,
            context,
            1,
            buffers[4].mob,
            1024,
            1150,
            8,
            0,
            1,
            1150,
            8,
            1,
            2,
            1149,
            12,
            0,
            2,
            0,
            1161,
            8,
            UINT_MAX,
            0,
            1160,
            4,
            1,
            1197,
            32,
            0,
            0x103,
            0,
            0,
            0,
            0x10001,
            0x3f800000,
            0,
            1164,
            4,
            0,
            1174,
            28,
            0,
            0,
            0,
            wb,
            hb,
            0,
            0x3f800000,
            1152,
            8,
            3,
            0,
            1104,
            4,
            destination,
        };
        device.packet(commands, sizeof(commands));
        device.signal(1);
        device.wait(1);
    }

    void reject_clear(Device &device, UINT source)
    {
        const UINT commands[] = {1188,
                                 4,
                                 0,
                                 1187,
                                 28,
                                 0,
                                 source,
                                 2,
                                 3,
                                 0,
                                 0,
                                 1,
                                 THUFUR_EXT_CLEAR_VIEW,
                                 28,
                                 1,
                                 0,
                                 0x3f800000,
                                 0,
                                 0,
                                 0x3f800000,
                                 0};
        device.packet(commands, sizeof(commands));
        device.expect_fault(THUFUR_EXT_FAULT_MEMORY);
        device.destroy_context();
        record("read-only-clear-rejected", 1);
    }

    void destroy(Device &device)
    {
        const UINT tables[] = {
            1207, 16, context, UINT_MAX, types[0], 0,
            1207, 16, context, UINT_MAX, types[1], 0,
            1207, 16, context, UINT_MAX, types[2], 0,
            1207, 16, context, UINT_MAX, types[3], 0,
        };
        if (device.context) {
            device.packet(tables, sizeof(tables));
            device.signal(3);
            device.wait(3);
        }
        D3DKMT_DESTROYALLOCATION2 destroy = {};
        destroy.hDevice = device.device;
        destroy.phAllocationList = allocations;
        destroy.AllocationCount = ARRAYSIZE(allocations);
        status("destroy-sampling-buffers", KMT(DestroyAllocation2)(&destroy));
    }
};
