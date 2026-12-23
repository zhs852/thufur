// SPDX-License-Identifier: CC-BY-4.0
// Adapted from Microsoft D3D11 Fixed Function Tessellator Reference (May 7,
// 2012), Amar Patel, Microsoft. Source and license:
// https://microsoft.github.io/DirectX-Specs/d3d/archive/images/d3d11/tessellator.cpp
// https://github.com/microsoft/DirectX-Specs/blob/master/LICENSE
// Changes: Metal device output storage, thread address spaces, fixed-point
// conversion for clamped factors, and removal of HLSL helpers and Xbox mode.
// Domain positions use 16 fractional bits; connectivity uses the D3D ruler
// rule.
namespace thufur_tess
{
#define D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR 1
#define D3D11_TESSELLATOR_MAX_ODD_TESSELLATION_FACTOR 63
#define D3D11_TESSELLATOR_MIN_EVEN_TESSELLATION_FACTOR 2
#define D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR 64

#define D3D11_TESSELLATOR_MIN_ISOLINE_DENSITY_TESSELLATION_FACTOR 1
#define D3D11_TESSELLATOR_MAX_ISOLINE_DENSITY_TESSELLATION_FACTOR 64

#define D3D11_TESSELLATOR_MAX_TESSELLATION_FACTOR 64

enum D3D11_TESSELLATOR_PARTITIONING {
    D3D11_TESSELLATOR_PARTITIONING_INTEGER,
    D3D11_TESSELLATOR_PARTITIONING_POW2,
    D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD,
    D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_EVEN
};

enum D3D11_TESSELLATOR_OUTPUT_PRIMITIVE {
    D3D11_TESSELLATOR_OUTPUT_POINT,
    D3D11_TESSELLATOR_OUTPUT_LINE,
    D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CW,
    D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CCW,
};

typedef struct DOMAIN_POINT {
    float u;
    float v;
} DOMAIN_POINT;

typedef unsigned int FXP;

class CHWTessellator
{

  public:
    void Init(D3D11_TESSELLATOR_PARTITIONING partitioning,
              D3D11_TESSELLATOR_OUTPUT_PRIMITIVE outputPrimitive);

    void TessellateIsoLineDomain(float TessFactor_V_LineDensity,
                                 float TessFactor_U_LineDetail);

    void TessellateTriDomain(float TessFactor_Ueq0, float TessFactor_Veq0,
                             float TessFactor_Weq0, float TessFactor_Inside);

    void TessellateQuadDomain(float TessFactor_Ueq0, float TessFactor_Veq0,
                              float TessFactor_Ueq1, float TessFactor_Veq1,
                              float TessFactor_InsideU,
                              float TessFactor_InsideV);

    int GetPointCount();
    int GetIndexCount();

    device DOMAIN_POINT *GetPoints();

    device int *GetIndices();

    CHWTessellator(device DOMAIN_POINT *points, device int *indices);

    enum { U = 0 };
    enum { V = 1 };
    enum { W = 2 };
    enum { Ueq0 = 0 };
    enum { Veq0 = 1 };
    enum { Weq0 = 2 };

    enum { Ueq1 = 2 };
    enum { Veq1 = 3 };

    enum { QUAD_AXES = 2 };
    enum { QUAD_EDGES = 4 };
    enum { TRI_EDGES = 3 };

    enum TESSELLATOR_PARITY { TESSELLATOR_PARITY_EVEN, TESSELLATOR_PARITY_ODD };

  private:
    TESSELLATOR_PARITY m_originalParity;
    TESSELLATOR_PARITY m_parity;

    D3D11_TESSELLATOR_PARTITIONING m_originalPartitioning;
    D3D11_TESSELLATOR_PARTITIONING m_partitioning;
    D3D11_TESSELLATOR_OUTPUT_PRIMITIVE m_outputPrimitive;
    device DOMAIN_POINT *m_Point;
    device int *m_Index;
    int m_NumPoints;
    int m_NumIndices;

    typedef struct TESS_FACTOR_CONTEXT {
        FXP fxpInvNumSegmentsOnFloorTessFactor;
        FXP fxpInvNumSegmentsOnCeilTessFactor;
        FXP fxpHalfTessFactorFraction;
        int numHalfTessFactorPoints;
        int splitPointOnFloorHalfTessFactor;
    } TESS_FACTOR_CONTEXT;
    void ComputeTessFactorContext(FXP fxpTessFactor,
                                  thread TESS_FACTOR_CONTEXT &TessFactorCtx);
    void PlacePointIn1D(thread const TESS_FACTOR_CONTEXT &TessFactorCtx,
                        int point, thread FXP &fxpLocation);

    int NumPointsForTessFactor(FXP fxpTessFactor);

    bool Odd()
    {
        return (m_parity == TESSELLATOR_PARITY_ODD) ? true : false;
    }
    void SetTessellationParity(TESSELLATOR_PARITY parity)
    {
        m_parity = parity;
    }

    bool HWIntegerPartitioning()
    {
        return ((m_partitioning == D3D11_TESSELLATOR_PARTITIONING_INTEGER) ||
                (m_partitioning == D3D11_TESSELLATOR_PARTITIONING_POW2))
                   ? true
                   : false;
    }

    void RestorePartitioning()
    {
        m_partitioning = m_originalPartitioning;
    };
    void OverridePartitioning(D3D11_TESSELLATOR_PARTITIONING partitioning)
    {
        m_partitioning = partitioning;
    }

    int DefinePoint(FXP u, FXP v, int pointStorageOffset);
    void DefineIndex(int index, int indexStorageOffset);
    void DefineClockwiseTriangle(int index0, int index1, int index2,
                                 int indexStorageBaseOffset);

    void DumpAllPoints();

    void DumpAllPointsAsInOrderLineList();

    typedef struct PROCESSED_TESS_FACTORS_ISOLINE {
        TESSELLATOR_PARITY lineDensityParity;
        TESSELLATOR_PARITY lineDetailParity;
        TESS_FACTOR_CONTEXT lineDensityTessFactorCtx;
        TESS_FACTOR_CONTEXT lineDetailTessFactorCtx;
        bool bPatchCulled;
        int numPointsPerLine;
        int numLines;
    } PROCESSED_TESS_FACTORS_ISOLINE;
    typedef struct PROCESSED_TESS_FACTORS_TRI {
        FXP outsideTessFactor[TRI_EDGES];
        FXP insideTessFactor;
        TESSELLATOR_PARITY outsideTessFactorParity[TRI_EDGES];
        TESSELLATOR_PARITY insideTessFactorParity;
        TESS_FACTOR_CONTEXT outsideTessFactorCtx[TRI_EDGES];
        TESS_FACTOR_CONTEXT insideTessFactorCtx;
        bool bJustDoMinimumTessFactor;
        bool bPatchCulled;

        int numPointsForOutsideEdge[TRI_EDGES];
        int numPointsForInsideTessFactor;
        int insideEdgePointBaseOffset;
    } PROCESSED_TESS_FACTORS_TRI;
    typedef struct PROCESSED_TESS_FACTORS_QUAD {
        FXP outsideTessFactor[QUAD_EDGES];
        FXP insideTessFactor[QUAD_AXES];
        TESSELLATOR_PARITY outsideTessFactorParity[QUAD_EDGES];
        TESSELLATOR_PARITY insideTessFactorParity[QUAD_AXES];
        TESS_FACTOR_CONTEXT outsideTessFactorCtx[QUAD_EDGES];
        TESS_FACTOR_CONTEXT insideTessFactorCtx[QUAD_AXES];
        bool bJustDoMinimumTessFactor;
        bool bPatchCulled;

        int numPointsForOutsideEdge[QUAD_EDGES];
        int numPointsForInsideTessFactor[QUAD_AXES];
        int insideEdgePointBaseOffset;
    } PROCESSED_TESS_FACTORS_QUAD;

    void IsoLineProcessTessFactors(
        float TessFactor_V_LineDensity, float TessFactor_U_LineDetail,
        thread PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors);
    void IsoLineGeneratePoints(
        thread const PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors);
    void IsoLineGenerateConnectivity(
        thread const PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors);
    void TriProcessTessFactors(
        float tessFactor_Ueq0, float TessFactor_Veq0, float TessFactor_Weq0,
        float insideTessFactor,
        thread PROCESSED_TESS_FACTORS_TRI &processedTessFactors);
    void TriGeneratePoints(
        thread const PROCESSED_TESS_FACTORS_TRI &processedTessFactors);
    void TriGenerateConnectivity(
        thread const PROCESSED_TESS_FACTORS_TRI &processedTessFactors);
    void QuadProcessTessFactors(
        float tessFactor_Ueq0, float tessFactor_Veq0, float tessFactor_Ueq1,
        float tessFactor_Veq1, float insideTessFactor_U,
        float insideTessFactor_V,
        thread PROCESSED_TESS_FACTORS_QUAD &processedTessFactors);
    void QuadGeneratePoints(
        thread const PROCESSED_TESS_FACTORS_QUAD &processedTessFactors);
    void QuadGenerateConnectivity(
        thread const PROCESSED_TESS_FACTORS_QUAD &processedTessFactors);

    void StitchTransition(int baseIndexOffset, int insideEdgePointBaseOffset,
                          int insideNumHalfTessFactorPoints,
                          TESSELLATOR_PARITY insideEdgeTessFactorParity,
                          int outsideEdgePointBaseOffset,
                          int outsideNumHalfTessFactorPoints,
                          TESSELLATOR_PARITY outsideEdgeTessFactorParity);

    enum DIAGONALS {
        DIAGONALS_INSIDE_TO_OUTSIDE,
        DIAGONALS_INSIDE_TO_OUTSIDE_EXCEPT_MIDDLE,
        DIAGONALS_MIRRORED
    };

    void StitchRegular(bool bTrapezoid, DIAGONALS diagonals,
                       int baseIndexOffset, int numInsideEdgePoints,
                       int insideEdgePointBaseOffset,
                       int outsideEdgePointBaseOffset);

    int PatchIndexValue(int index);
    typedef struct INDEX_PATCH_CONTEXT {
        int insidePointIndexDeltaToRealValue;
        int insidePointIndexBadValue;
        int insidePointIndexReplacementValue;
        int outsidePointIndexPatchBase;
        int outsidePointIndexDeltaToRealValue;
        int outsidePointIndexBadValue;
        int outsidePointIndexReplacementValue;
    } INDEX_PATCH_CONTEXT;
    void SetUsingPatchedIndices(bool bUsingPatchedIndices)
    {
        m_bUsingPatchedIndices = bUsingPatchedIndices;
    }

    typedef struct INDEX_PATCH_CONTEXT2 {
        int baseIndexToInvert;
        int indexInversionEndPoint;
        int cornerCaseBadValue;
        int cornerCaseReplacementValue;
    } INDEX_PATCH_CONTEXT2;
    void SetUsingPatchedIndices2(bool bUsingPatchedIndices)
    {
        m_bUsingPatchedIndices2 = bUsingPatchedIndices;
    }
    bool m_bUsingPatchedIndices;
    bool m_bUsingPatchedIndices2;
    INDEX_PATCH_CONTEXT m_IndexPatchContext;
    INDEX_PATCH_CONTEXT2 m_IndexPatchContext2;
};

#define min(x, y) (x < y ? x : y)
#define max(x, y) (x > y ? x : y)

bool isNaN(float a)
{
    const int exponentMask = 0x7f800000;
    const int mantissaMask = 0x007fffff;
    int u = as_type<int>(a);
    return (((u & exponentMask) == exponentMask) && (u & mantissaMask));
}

float flush(float a)
{
    const int minNormalizedFloat = 0x00800000;
    const int signBit = 0x80000000;
    const int signBitComplement = 0x7fffffff;
    int b = (as_type<int>(a)) & signBitComplement;
    if (b < minNormalizedFloat) {
        b = signBit & (as_type<int>(a));
        return as_type<float>(b);
    }
    return a;
}

float d3d_min(float a, float b)
{
    float _a = flush(a);
    float _b = flush(b);
    if (isNaN(_b)) {
        return a;
    } else if ((_a == 0) && (_b == 0)) {
        return ((as_type<int>(_a)) & 0x80000000) ? a : b;
    }
    return _a < _b ? a : b;
}

float d3d_max(float a, float b)
{
    float _a = flush(a);
    float _b = flush(b);

    if (isNaN(_b)) {
        return a;
    } else if ((_a == 0) && (_b == 0)) {
        return ((as_type<int>(_b)) & 0x80000000) ? a : b;
    }
    return _a >= _b ? a : b;
}

#define FXP_FRACTION_BITS 16
#define FXP_FRACTION_MASK 0x0000ffff
#define FXP_INTEGER_MASK 0x7fff0000
#define FXP_ONE (1 << FXP_FRACTION_BITS)
#define FXP_ONE_THIRD 0x00005555
#define FXP_TWO_THIRDS 0x0000aaaa
#define FXP_ONE_HALF 0x00008000

constant FXP
    s_fixedReciprocal[D3D11_TESSELLATOR_MAX_TESSELLATION_FACTOR + 1] = {
        0xffffffff, 0x10000, 0x8000, 0x5555, 0x4000, 0x3333, 0x2aab, 0x2492,
        0x2000,     0x1c72,  0x199a, 0x1746, 0x1555, 0x13b1, 0x1249, 0x1111,
        0x1000,     0xf0f,   0xe39,  0xd79,  0xccd,  0xc31,  0xba3,  0xb21,
        0xaab,      0xa3d,   0x9d9,  0x97b,  0x925,  0x8d4,  0x889,  0x842,
        0x800,      0x7c2,   0x788,  0x750,  0x71c,  0x6eb,  0x6bd,  0x690,
        0x666,      0x63e,   0x618,  0x5f4,  0x5d1,  0x5b0,  0x591,  0x572,
        0x555,      0x539,   0x51f,  0x505,  0x4ec,  0x4d5,  0x4be,  0x4a8,
        0x492,      0x47e,   0x46a,  0x457,  0x444,  0x432,  0x421,  0x410,
        0x400,
};

#define FLOAT_ONE 1.0f

FXP floatToFixed(thread const float &input)
{
    return uint(rint(input * 65536.0f));
}

float fixedToFloat(thread const FXP &input)
{

    return ((float)(input >> FXP_FRACTION_BITS) +
            (float)(input & FXP_FRACTION_MASK) / (1 << FXP_FRACTION_BITS));
}

bool isEven(thread const float &input)
{
    return (((int)input) & 1) ? false : true;
}

FXP fxpCeil(thread const FXP &input)
{
    if (input & FXP_FRACTION_MASK) {
        return (input & FXP_INTEGER_MASK) + FXP_ONE;
    }
    return input;
}

FXP fxpFloor(thread const FXP &input)
{
    return (input & FXP_INTEGER_MASK);
}

CHWTessellator::CHWTessellator(device DOMAIN_POINT *points, device int *indices)
{
    m_parity = TESSELLATOR_PARITY_EVEN;
    m_Point = points;
    m_Index = indices;
    m_NumPoints = 0;
    m_NumIndices = 0;
    m_bUsingPatchedIndices = false;
    m_bUsingPatchedIndices2 = false;
}

void CHWTessellator::Init(D3D11_TESSELLATOR_PARTITIONING partitioning,
                          D3D11_TESSELLATOR_OUTPUT_PRIMITIVE outputPrimitive)
{
    m_partitioning = partitioning;
    m_originalPartitioning = partitioning;
    switch (partitioning) {
    case D3D11_TESSELLATOR_PARTITIONING_INTEGER:
    default:
        break;
    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD:
        m_parity = TESSELLATOR_PARITY_ODD;
        break;
    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_EVEN:
        m_parity = TESSELLATOR_PARITY_EVEN;
        break;
    }
    m_originalParity = m_parity;
    m_outputPrimitive = outputPrimitive;
    m_NumPoints = 0;
    m_NumIndices = 0;
}

void CHWTessellator::TessellateQuadDomain(
    float tessFactor_Ueq0, float tessFactor_Veq0, float tessFactor_Ueq1,
    float tessFactor_Veq1, float insideTessFactor_U, float insideTessFactor_V)
{
    PROCESSED_TESS_FACTORS_QUAD processedTessFactors;
    QuadProcessTessFactors(tessFactor_Ueq0, tessFactor_Veq0, tessFactor_Ueq1,
                           tessFactor_Veq1, insideTessFactor_U,
                           insideTessFactor_V, processedTessFactors);

    if (processedTessFactors.bPatchCulled) {
        m_NumPoints = 0;
        m_NumIndices = 0;
        return;
    } else if (processedTessFactors.bJustDoMinimumTessFactor) {
        DefinePoint(0, 0, 0);
        DefinePoint(FXP_ONE, 0, 1);
        DefinePoint(FXP_ONE, FXP_ONE, 2);
        DefinePoint(0, FXP_ONE, 3);
        m_NumPoints = 4;

        switch (m_outputPrimitive) {
        case D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CW:
        case D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CCW:

            DefineClockwiseTriangle(0, 1, 3, 0);
            DefineClockwiseTriangle(1, 2, 3, 3);
            m_NumIndices = 6;
            break;
        case D3D11_TESSELLATOR_OUTPUT_POINT:
            DumpAllPoints();
            break;
        case D3D11_TESSELLATOR_OUTPUT_LINE:
            DumpAllPointsAsInOrderLineList();
            break;
        }
        return;
    }

    QuadGeneratePoints(processedTessFactors);

    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_POINT) {
        DumpAllPoints();
        return;
    }
    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_LINE) {
        DumpAllPointsAsInOrderLineList();
        return;
    }

    QuadGenerateConnectivity(processedTessFactors);
}

void CHWTessellator::QuadProcessTessFactors(
    float tessFactor_Ueq0, float tessFactor_Veq0, float tessFactor_Ueq1,
    float tessFactor_Veq1, float insideTessFactor_U, float insideTessFactor_V,
    thread PROCESSED_TESS_FACTORS_QUAD &processedTessFactors)
{

    if (!(tessFactor_Ueq0 > 0) || !(tessFactor_Veq0 > 0) ||
        !(tessFactor_Ueq1 > 0) || !(tessFactor_Veq1 > 0)) {
        processedTessFactors.bPatchCulled = true;
        return;
    } else {
        processedTessFactors.bPatchCulled = false;
    }

    float lowerBound, upperBound;
    switch (m_originalPartitioning) {
    case D3D11_TESSELLATOR_PARTITIONING_INTEGER:
    case D3D11_TESSELLATOR_PARTITIONING_POW2:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_EVEN:
        lowerBound = D3D11_TESSELLATOR_MIN_EVEN_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_ODD_TESSELLATION_FACTOR;
        break;
    }

    tessFactor_Ueq0 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Ueq0));
    tessFactor_Veq0 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Veq0));
    tessFactor_Ueq1 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Ueq1));
    tessFactor_Veq1 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Veq1));

    if (HWIntegerPartitioning()) {
        tessFactor_Ueq0 = ceil(tessFactor_Ueq0);
        tessFactor_Veq0 = ceil(tessFactor_Veq0);
        tessFactor_Ueq1 = ceil(tessFactor_Ueq1);
        tessFactor_Veq1 = ceil(tessFactor_Veq1);
    }

    if (D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD ==
        m_originalPartitioning) {
#define EPSILON 0.0000152587890625f
#define MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON                                   \
    (D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR + EPSILON / 2)

        if ((tessFactor_Ueq0 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (tessFactor_Veq0 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (tessFactor_Ueq1 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (tessFactor_Veq1 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (insideTessFactor_U > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (insideTessFactor_V > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON)) {

            lowerBound =
                D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR + EPSILON;
        }
    }

    insideTessFactor_U =
        d3d_min(upperBound, d3d_max(lowerBound, insideTessFactor_U));
    insideTessFactor_V =
        d3d_min(upperBound, d3d_max(lowerBound, insideTessFactor_V));

    if (HWIntegerPartitioning()) {
        insideTessFactor_U = ceil(insideTessFactor_U);
        insideTessFactor_V = ceil(insideTessFactor_V);
    }

    m_NumPoints = 0;
    m_NumIndices = 0;

    float outsideTessFactor[QUAD_EDGES] = {tessFactor_Ueq0, tessFactor_Veq0,
                                           tessFactor_Ueq1, tessFactor_Veq1};
    float insideTessFactor[QUAD_AXES] = {insideTessFactor_U,
                                         insideTessFactor_V};
    int edge, axis;
    if (HWIntegerPartitioning()) {
        for (edge = 0; edge < QUAD_EDGES; edge++) {
            int edgeEven = isEven(outsideTessFactor[edge]);
            processedTessFactors.outsideTessFactorParity[edge] =
                edgeEven ? TESSELLATOR_PARITY_EVEN : TESSELLATOR_PARITY_ODD;
        }
        for (axis = 0; axis < QUAD_AXES; axis++) {
            processedTessFactors.insideTessFactorParity[axis] =
                (isEven(insideTessFactor[axis]) ||
                 (FLOAT_ONE == insideTessFactor[axis]))
                    ? TESSELLATOR_PARITY_EVEN
                    : TESSELLATOR_PARITY_ODD;
        }
    } else {
        for (edge = 0; edge < QUAD_EDGES; edge++) {
            processedTessFactors.outsideTessFactorParity[edge] =
                m_originalParity;
        }
        processedTessFactors.insideTessFactorParity[U] =
            processedTessFactors.insideTessFactorParity[V] = m_originalParity;
    }

    for (edge = 0; edge < QUAD_EDGES; edge++) {
        processedTessFactors.outsideTessFactor[edge] =
            floatToFixed(outsideTessFactor[edge]);
    }
    for (axis = 0; axis < QUAD_AXES; axis++) {
        processedTessFactors.insideTessFactor[axis] =
            floatToFixed(insideTessFactor[axis]);
    }

    if (HWIntegerPartitioning() || Odd()) {

        if ((FXP_ONE == processedTessFactors.insideTessFactor[U]) &&
            (FXP_ONE == processedTessFactors.insideTessFactor[V]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Ueq0]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Veq0]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Ueq1]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Veq1])) {
            processedTessFactors.bJustDoMinimumTessFactor = true;
            return;
        }
    }
    processedTessFactors.bJustDoMinimumTessFactor = false;

    for (int edge = 0; edge < QUAD_EDGES; edge++) {
        SetTessellationParity(
            processedTessFactors.outsideTessFactorParity[edge]);
        ComputeTessFactorContext(
            processedTessFactors.outsideTessFactor[edge],
            processedTessFactors.outsideTessFactorCtx[edge]);
    }

    for (int axis = 0; axis < QUAD_AXES; axis++) {
        SetTessellationParity(
            processedTessFactors.insideTessFactorParity[axis]);
        ComputeTessFactorContext(
            processedTessFactors.insideTessFactor[axis],
            processedTessFactors.insideTessFactorCtx[axis]);
    }

    for (int edge = 0; edge < QUAD_EDGES; edge++) {
        SetTessellationParity(
            processedTessFactors.outsideTessFactorParity[edge]);
        processedTessFactors.numPointsForOutsideEdge[edge] =
            NumPointsForTessFactor(
                processedTessFactors.outsideTessFactor[edge]);
        m_NumPoints += processedTessFactors.numPointsForOutsideEdge[edge];
    }
    m_NumPoints -= 4;

    for (int axis = 0; axis < QUAD_AXES; axis++) {
        SetTessellationParity(
            processedTessFactors.insideTessFactorParity[axis]);
        processedTessFactors.numPointsForInsideTessFactor[axis] =
            NumPointsForTessFactor(processedTessFactors.insideTessFactor[axis]);
        int pointCountMin = (TESSELLATOR_PARITY_ODD ==
                             processedTessFactors.insideTessFactorParity[axis])
                                ? 4
                                : 3;

        processedTessFactors.numPointsForInsideTessFactor[axis] =
            max(pointCountMin,
                processedTessFactors.numPointsForInsideTessFactor[axis]);
    }

    processedTessFactors.insideEdgePointBaseOffset = m_NumPoints;

    int numInteriorPoints =
        (processedTessFactors.numPointsForInsideTessFactor[U] - 2) *
        (processedTessFactors.numPointsForInsideTessFactor[V] - 2);
    m_NumPoints += numInteriorPoints;
}

void CHWTessellator::QuadGeneratePoints(
    thread const PROCESSED_TESS_FACTORS_QUAD &processedTessFactors)
{

    int pointOffset = 0;
    int edge;
    for (edge = 0; edge < QUAD_EDGES; edge++) {
        int parity = edge & 0x1;
        int startPoint = 0;
        int endPoint = processedTessFactors.numPointsForOutsideEdge[edge] - 1;
        for (int p = startPoint; p < endPoint; p++, pointOffset++) {
            FXP fxpParam;
            int q = ((edge == 1) || (edge == 2)) ? p : endPoint - p;
            SetTessellationParity(
                processedTessFactors.outsideTessFactorParity[edge]);
            PlacePointIn1D(processedTessFactors.outsideTessFactorCtx[edge], q,
                           fxpParam);
            if (parity) {
                DefinePoint(fxpParam, (edge == 3) ? FXP_ONE : 0, pointOffset);
            } else {
                DefinePoint((edge == 2) ? FXP_ONE : 0, fxpParam, pointOffset);
            }
        }
    }

    const int startRing = 1;
    int minNumPointsForTessFactor =
        min(processedTessFactors.numPointsForInsideTessFactor[U],
            processedTessFactors.numPointsForInsideTessFactor[V]);
    int numRings = (minNumPointsForTessFactor >> 1);
    for (int ring = startRing; ring < numRings; ring++) {
        int startPoint = ring;
        int endPoint[QUAD_AXES] = {
            processedTessFactors.numPointsForInsideTessFactor[U] - 1 -
                startPoint,
            processedTessFactors.numPointsForInsideTessFactor[V] - 1 -
                startPoint};

        for (edge = 0; edge < QUAD_EDGES; edge++) {
            int parity[QUAD_AXES] = {edge & 0x1, ((edge + 1) & 0x1)};
            int perpendicularAxisPoint =
                (edge < 2) ? startPoint : endPoint[parity[0]];
            FXP fxpPerpParam;
            SetTessellationParity(
                processedTessFactors.insideTessFactorParity[parity[0]]);
            PlacePointIn1D(processedTessFactors.insideTessFactorCtx[parity[0]],
                           perpendicularAxisPoint, fxpPerpParam);
            SetTessellationParity(
                processedTessFactors.insideTessFactorParity[parity[1]]);
            for (int p = startPoint; p < endPoint[parity[1]];
                 p++, pointOffset++) {
                FXP fxpParam;
                int q = ((edge == 1) || (edge == 2))
                            ? p
                            : endPoint[parity[1]] - (p - startPoint);
                PlacePointIn1D(
                    processedTessFactors.insideTessFactorCtx[parity[1]], q,
                    fxpParam);
                if (parity[1]) {
                    DefinePoint(fxpPerpParam, fxpParam, pointOffset);
                } else {
                    DefinePoint(fxpParam, fxpPerpParam, pointOffset);
                }
            }
        }
    }

    if ((processedTessFactors.numPointsForInsideTessFactor[U] >
         processedTessFactors.numPointsForInsideTessFactor[V]) &&
        (TESSELLATOR_PARITY_EVEN ==
         processedTessFactors.insideTessFactorParity[V])) {
        int startPoint = numRings;
        int endPoint = processedTessFactors.numPointsForInsideTessFactor[U] -
                       1 - startPoint;
        SetTessellationParity(processedTessFactors.insideTessFactorParity[U]);
        for (int p = startPoint; p <= endPoint; p++, pointOffset++) {
            FXP fxpParam;
            PlacePointIn1D(processedTessFactors.insideTessFactorCtx[U], p,
                           fxpParam);
            DefinePoint(fxpParam, FXP_ONE_HALF, pointOffset);
        }
    } else if ((processedTessFactors.numPointsForInsideTessFactor[V] >=
                processedTessFactors.numPointsForInsideTessFactor[U]) &&
               (TESSELLATOR_PARITY_EVEN ==
                processedTessFactors.insideTessFactorParity[U])) {
        int startPoint = numRings;
        int endPoint;
        FXP fxpParam;
        endPoint = processedTessFactors.numPointsForInsideTessFactor[V] - 1 -
                   startPoint;
        SetTessellationParity(processedTessFactors.insideTessFactorParity[V]);
        for (int p = endPoint; p >= startPoint; p--, pointOffset++) {
            PlacePointIn1D(processedTessFactors.insideTessFactorCtx[V], p,
                           fxpParam);
            DefinePoint(FXP_ONE_HALF, fxpParam, pointOffset);
        }
    }
}

void CHWTessellator::QuadGenerateConnectivity(
    thread const PROCESSED_TESS_FACTORS_QUAD &processedTessFactors)
{

    const int startRing = 1;
    int numPointRowsToCenter[QUAD_AXES] = {
        ((processedTessFactors.numPointsForInsideTessFactor[U] + 1) >> 1),
        ((processedTessFactors.numPointsForInsideTessFactor[V] + 1) >> 1)};
    int numRings = min(numPointRowsToCenter[U], numPointRowsToCenter[V]);
    int degeneratePointRing[QUAD_AXES] = {

        (TESSELLATOR_PARITY_EVEN ==
         processedTessFactors.insideTessFactorParity[V])
            ? numPointRowsToCenter[V] - 1
            : -1,
        (TESSELLATOR_PARITY_EVEN ==
         processedTessFactors.insideTessFactorParity[U])
            ? numPointRowsToCenter[U] - 1
            : -1};

    thread const TESS_FACTOR_CONTEXT *outsideTessFactorCtx[QUAD_EDGES] = {
        &processedTessFactors.outsideTessFactorCtx[Ueq0],
        &processedTessFactors.outsideTessFactorCtx[Veq0],
        &processedTessFactors.outsideTessFactorCtx[Ueq1],
        &processedTessFactors.outsideTessFactorCtx[Veq1]};
    TESSELLATOR_PARITY outsideTessFactorParity[QUAD_EDGES] = {
        processedTessFactors.outsideTessFactorParity[Ueq0],
        processedTessFactors.outsideTessFactorParity[Veq0],
        processedTessFactors.outsideTessFactorParity[Ueq1],
        processedTessFactors.outsideTessFactorParity[Veq1]};
    int numPointsForOutsideEdge[QUAD_EDGES] = {
        processedTessFactors.numPointsForOutsideEdge[Ueq0],
        processedTessFactors.numPointsForOutsideEdge[Veq0],
        processedTessFactors.numPointsForOutsideEdge[Ueq1],
        processedTessFactors.numPointsForOutsideEdge[Veq1]};

    int insideEdgePointBaseOffset =
        processedTessFactors.insideEdgePointBaseOffset;
    int outsideEdgePointBaseOffset = 0;
    int edge;
    for (int ring = startRing; ring < numRings; ring++) {
        int numPointsForInsideEdge[QUAD_AXES] = {
            processedTessFactors.numPointsForInsideTessFactor[U] - 2 * ring,
            processedTessFactors.numPointsForInsideTessFactor[V] - 2 * ring};

        int edge0InsidePointBaseOffset = insideEdgePointBaseOffset;
        int edge0OutsidePointBaseOffset = outsideEdgePointBaseOffset;

        for (edge = 0; edge < QUAD_EDGES; edge++) {
            int parity = (edge + 1) & 0x1;

            int numTriangles = numPointsForInsideEdge[parity] +
                               numPointsForOutsideEdge[edge] - 2;
            int insideBaseOffset;
            int outsideBaseOffset;
            if (edge == 3)

            {
                if (ring == degeneratePointRing[parity]) {
                    m_IndexPatchContext2.baseIndexToInvert =
                        insideEdgePointBaseOffset + 1;
                    m_IndexPatchContext2.cornerCaseBadValue =
                        outsideEdgePointBaseOffset +
                        numPointsForOutsideEdge[edge] - 1;
                    m_IndexPatchContext2.cornerCaseReplacementValue =
                        edge0OutsidePointBaseOffset;
                    m_IndexPatchContext2.indexInversionEndPoint =
                        (m_IndexPatchContext2.baseIndexToInvert << 1) - 1;
                    insideBaseOffset = m_IndexPatchContext2.baseIndexToInvert;
                    outsideBaseOffset = outsideEdgePointBaseOffset;
                    SetUsingPatchedIndices2(true);
                } else {
                    m_IndexPatchContext.insidePointIndexDeltaToRealValue =
                        insideEdgePointBaseOffset;
                    m_IndexPatchContext.insidePointIndexBadValue =
                        numPointsForInsideEdge[parity] - 1;
                    m_IndexPatchContext.insidePointIndexReplacementValue =
                        edge0InsidePointBaseOffset;
                    m_IndexPatchContext.outsidePointIndexPatchBase =
                        m_IndexPatchContext.insidePointIndexBadValue + 1;
                    m_IndexPatchContext.outsidePointIndexDeltaToRealValue =
                        outsideEdgePointBaseOffset -
                        m_IndexPatchContext.outsidePointIndexPatchBase;
                    m_IndexPatchContext.outsidePointIndexBadValue =
                        m_IndexPatchContext.outsidePointIndexPatchBase +
                        numPointsForOutsideEdge[edge] - 1;
                    m_IndexPatchContext.outsidePointIndexReplacementValue =
                        edge0OutsidePointBaseOffset;

                    insideBaseOffset = 0;
                    outsideBaseOffset =
                        m_IndexPatchContext.outsidePointIndexPatchBase;
                    SetUsingPatchedIndices(true);
                }
            } else if ((edge == 2) && (ring == degeneratePointRing[parity])) {
                m_IndexPatchContext2.baseIndexToInvert =
                    insideEdgePointBaseOffset;
                m_IndexPatchContext2.cornerCaseBadValue = -1;
                m_IndexPatchContext2.cornerCaseReplacementValue = -1;
                m_IndexPatchContext2.indexInversionEndPoint =
                    m_IndexPatchContext2.baseIndexToInvert << 1;
                insideBaseOffset = m_IndexPatchContext2.baseIndexToInvert;
                outsideBaseOffset = outsideEdgePointBaseOffset;
                SetUsingPatchedIndices2(true);
            } else {
                insideBaseOffset = insideEdgePointBaseOffset;
                outsideBaseOffset = outsideEdgePointBaseOffset;
            }
            if (ring == startRing) {
                StitchTransition(
                    m_NumIndices, insideBaseOffset,
                    processedTessFactors.insideTessFactorCtx[parity]
                        .numHalfTessFactorPoints,
                    processedTessFactors.insideTessFactorParity[parity],
                    outsideBaseOffset,
                    outsideTessFactorCtx[edge]->numHalfTessFactorPoints,
                    outsideTessFactorParity[edge]);
            } else {
                StitchRegular(true, DIAGONALS_MIRRORED, m_NumIndices,
                              numPointsForInsideEdge[parity], insideBaseOffset,
                              outsideBaseOffset);
            }
            SetUsingPatchedIndices(false);
            SetUsingPatchedIndices2(false);
            m_NumIndices += numTriangles * 3;
            outsideEdgePointBaseOffset += numPointsForOutsideEdge[edge] - 1;
            if ((edge == 2) && (ring == degeneratePointRing[parity])) {
                insideEdgePointBaseOffset -= numPointsForInsideEdge[parity] - 1;
            } else {
                insideEdgePointBaseOffset += numPointsForInsideEdge[parity] - 1;
            }
            numPointsForOutsideEdge[edge] = numPointsForInsideEdge[parity];
        }
        if (startRing == ring) {
            for (edge = 0; edge < QUAD_EDGES; edge++) {
                outsideTessFactorCtx[edge] =
                    &processedTessFactors.insideTessFactorCtx[edge & 1];
                outsideTessFactorParity[edge] =
                    processedTessFactors.insideTessFactorParity[edge & 1];
            }
        }
    }

    if ((processedTessFactors.numPointsForInsideTessFactor[U] >
         processedTessFactors.numPointsForInsideTessFactor[V]) &&
        (TESSELLATOR_PARITY_ODD ==
         processedTessFactors.insideTessFactorParity[V])) {
        SetUsingPatchedIndices2(true);
        int stripNumQuads =
            (((processedTessFactors.numPointsForInsideTessFactor[U] >> 1) -
              (processedTessFactors.numPointsForInsideTessFactor[V] >> 1))
             << 1) +
            ((TESSELLATOR_PARITY_EVEN ==
              processedTessFactors.insideTessFactorParity[U])
                 ? 2
                 : 1);
        m_IndexPatchContext2.baseIndexToInvert =
            outsideEdgePointBaseOffset + stripNumQuads + 2;
        m_IndexPatchContext2.cornerCaseBadValue =
            m_IndexPatchContext2.baseIndexToInvert;
        m_IndexPatchContext2.cornerCaseReplacementValue =
            outsideEdgePointBaseOffset;
        m_IndexPatchContext2.indexInversionEndPoint =
            m_IndexPatchContext2.baseIndexToInvert +
            m_IndexPatchContext2.baseIndexToInvert + stripNumQuads;
        StitchRegular(false, DIAGONALS_INSIDE_TO_OUTSIDE, m_NumIndices,
                      stripNumQuads + 1, m_IndexPatchContext2.baseIndexToInvert,
                      outsideEdgePointBaseOffset + 1);
        SetUsingPatchedIndices2(false);
        m_NumIndices += stripNumQuads * 6;
    } else if ((processedTessFactors.numPointsForInsideTessFactor[V] >=
                processedTessFactors.numPointsForInsideTessFactor[U]) &&
               (TESSELLATOR_PARITY_ODD ==
                processedTessFactors.insideTessFactorParity[U])) {
        SetUsingPatchedIndices2(true);
        int stripNumQuads =
            (((processedTessFactors.numPointsForInsideTessFactor[V] >> 1) -
              (processedTessFactors.numPointsForInsideTessFactor[U] >> 1))
             << 1) +
            ((TESSELLATOR_PARITY_EVEN ==
              processedTessFactors.insideTessFactorParity[V])
                 ? 2
                 : 1);
        m_IndexPatchContext2.baseIndexToInvert =
            outsideEdgePointBaseOffset + stripNumQuads + 1;
        m_IndexPatchContext2.cornerCaseBadValue = -1;
        m_IndexPatchContext2.indexInversionEndPoint =
            m_IndexPatchContext2.baseIndexToInvert +
            m_IndexPatchContext2.baseIndexToInvert + stripNumQuads;
        DIAGONALS diag = (TESSELLATOR_PARITY_EVEN ==
                          processedTessFactors.insideTessFactorParity[V])
                             ? DIAGONALS_INSIDE_TO_OUTSIDE
                             : DIAGONALS_INSIDE_TO_OUTSIDE_EXCEPT_MIDDLE;
        StitchRegular(false, diag, m_NumIndices, stripNumQuads + 1,
                      m_IndexPatchContext2.baseIndexToInvert,
                      outsideEdgePointBaseOffset);
        SetUsingPatchedIndices2(false);
        m_NumIndices += stripNumQuads * 6;
    }
}

void CHWTessellator::TessellateTriDomain(float tessFactor_Ueq0,
                                         float tessFactor_Veq0,
                                         float tessFactor_Weq0,
                                         float insideTessFactor)
{
    PROCESSED_TESS_FACTORS_TRI processedTessFactors;
    TriProcessTessFactors(tessFactor_Ueq0, tessFactor_Veq0, tessFactor_Weq0,
                          insideTessFactor, processedTessFactors);

    if (processedTessFactors.bPatchCulled) {
        m_NumPoints = 0;
        m_NumIndices = 0;
        return;
    } else if (processedTessFactors.bJustDoMinimumTessFactor) {
        DefinePoint(0, FXP_ONE, 0);
        DefinePoint(0, 0, 1);
        DefinePoint(FXP_ONE, 0, 2);
        m_NumPoints = 3;

        switch (m_outputPrimitive) {
        case D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CW:
        case D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CCW:

            DefineClockwiseTriangle(0, 1, 2, m_NumIndices);
            m_NumIndices = 3;
            break;
        case D3D11_TESSELLATOR_OUTPUT_POINT:
            DumpAllPoints();
            break;
        case D3D11_TESSELLATOR_OUTPUT_LINE:
            DumpAllPointsAsInOrderLineList();
            break;
        }
        return;
    }

    TriGeneratePoints(processedTessFactors);

    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_POINT) {
        DumpAllPoints();
        return;
    }
    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_LINE) {
        DumpAllPointsAsInOrderLineList();
        return;
    }

    TriGenerateConnectivity(processedTessFactors);
}

void CHWTessellator::TriProcessTessFactors(
    float tessFactor_Ueq0, float tessFactor_Veq0, float tessFactor_Weq0,
    float insideTessFactor,
    thread PROCESSED_TESS_FACTORS_TRI &processedTessFactors)
{

    if (!(tessFactor_Ueq0 > 0) || !(tessFactor_Veq0 > 0) ||
        !(tessFactor_Weq0 > 0)) {
        processedTessFactors.bPatchCulled = true;
        return;
    } else {
        processedTessFactors.bPatchCulled = false;
    }

    float lowerBound, upperBound;
    switch (m_originalPartitioning) {
    case D3D11_TESSELLATOR_PARTITIONING_INTEGER:
    case D3D11_TESSELLATOR_PARTITIONING_POW2:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_EVEN:
        lowerBound = D3D11_TESSELLATOR_MIN_EVEN_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_ODD_TESSELLATION_FACTOR;
        break;
    }

    tessFactor_Ueq0 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Ueq0));
    tessFactor_Veq0 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Veq0));
    tessFactor_Weq0 = d3d_min(upperBound, d3d_max(lowerBound, tessFactor_Weq0));

    if (HWIntegerPartitioning()) {
        tessFactor_Ueq0 = ceil(tessFactor_Ueq0);
        tessFactor_Veq0 = ceil(tessFactor_Veq0);
        tessFactor_Weq0 = ceil(tessFactor_Weq0);
    }

    if (D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD ==
        m_originalPartitioning) {
        if ((tessFactor_Ueq0 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (tessFactor_Veq0 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON) ||
            (tessFactor_Weq0 > MIN_ODD_TESSFACTOR_PLUS_HALF_EPSILON))

        {

            lowerBound =
                D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR + EPSILON;
        }
    }

    insideTessFactor =
        d3d_min(upperBound, d3d_max(lowerBound, insideTessFactor));

    if (HWIntegerPartitioning()) {
        insideTessFactor = ceil(insideTessFactor);
    }

    m_NumPoints = 0;
    m_NumIndices = 0;

    float outsideTessFactor[TRI_EDGES] = {tessFactor_Ueq0, tessFactor_Veq0,
                                          tessFactor_Weq0};
    int edge;
    if (HWIntegerPartitioning()) {
        for (edge = 0; edge < TRI_EDGES; edge++) {
            int edgeEven = isEven(outsideTessFactor[edge]);
            processedTessFactors.outsideTessFactorParity[edge] =
                edgeEven ? TESSELLATOR_PARITY_EVEN : TESSELLATOR_PARITY_ODD;
        }
        processedTessFactors.insideTessFactorParity =
            (isEven(insideTessFactor) || (FLOAT_ONE == insideTessFactor))
                ? TESSELLATOR_PARITY_EVEN
                : TESSELLATOR_PARITY_ODD;
    } else {
        for (edge = 0; edge < TRI_EDGES; edge++) {
            processedTessFactors.outsideTessFactorParity[edge] =
                m_originalParity;
        }
        processedTessFactors.insideTessFactorParity = m_originalParity;
    }

    for (edge = 0; edge < TRI_EDGES; edge++) {
        processedTessFactors.outsideTessFactor[edge] =
            floatToFixed(outsideTessFactor[edge]);
    }
    processedTessFactors.insideTessFactor = floatToFixed(insideTessFactor);

    if (HWIntegerPartitioning() || Odd()) {

        if ((FXP_ONE == processedTessFactors.insideTessFactor) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Ueq0]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Veq0]) &&
            (FXP_ONE == processedTessFactors.outsideTessFactor[Weq0])) {
            processedTessFactors.bJustDoMinimumTessFactor = true;
            return;
        }
    }
    processedTessFactors.bJustDoMinimumTessFactor = false;

    for (edge = 0; edge < TRI_EDGES; edge++) {
        SetTessellationParity(
            processedTessFactors.outsideTessFactorParity[edge]);
        ComputeTessFactorContext(
            processedTessFactors.outsideTessFactor[edge],
            processedTessFactors.outsideTessFactorCtx[edge]);
    }
    SetTessellationParity(processedTessFactors.insideTessFactorParity);
    ComputeTessFactorContext(processedTessFactors.insideTessFactor,
                             processedTessFactors.insideTessFactorCtx);

    for (edge = 0; edge < TRI_EDGES; edge++) {
        SetTessellationParity(
            processedTessFactors.outsideTessFactorParity[edge]);
        processedTessFactors.numPointsForOutsideEdge[edge] =
            NumPointsForTessFactor(
                processedTessFactors.outsideTessFactor[edge]);
        m_NumPoints += processedTessFactors.numPointsForOutsideEdge[edge];
    }
    m_NumPoints -= 3;

    SetTessellationParity(processedTessFactors.insideTessFactorParity);
    processedTessFactors.numPointsForInsideTessFactor =
        NumPointsForTessFactor(processedTessFactors.insideTessFactor);
    {
        int pointCountMin = Odd() ? 4 : 3;

        processedTessFactors.numPointsForInsideTessFactor = max(
            pointCountMin, processedTessFactors.numPointsForInsideTessFactor);
    }

    processedTessFactors.insideEdgePointBaseOffset = m_NumPoints;

    {
        int numInteriorRings =
            (processedTessFactors.numPointsForInsideTessFactor >> 1) - 1;
        int numInteriorPoints;
        if (Odd()) {
            numInteriorPoints =
                TRI_EDGES *
                (numInteriorRings * (numInteriorRings + 1) - numInteriorRings);
        } else {
            numInteriorPoints =
                TRI_EDGES * (numInteriorRings * (numInteriorRings + 1)) + 1;
        }
        m_NumPoints += numInteriorPoints;
    }
}

void CHWTessellator::TriGeneratePoints(
    thread const PROCESSED_TESS_FACTORS_TRI &processedTessFactors)
{

    int pointOffset = 0;
    int edge;
    for (edge = 0; edge < TRI_EDGES; edge++) {
        int parity = edge & 0x1;
        int startPoint = 0;
        int endPoint = processedTessFactors.numPointsForOutsideEdge[edge] - 1;
        for (int p = startPoint; p < endPoint; p++, pointOffset++) {
            FXP fxpParam;
            int q = (parity) ? p : endPoint - p;

            SetTessellationParity(
                processedTessFactors.outsideTessFactorParity[edge]);
            PlacePointIn1D(processedTessFactors.outsideTessFactorCtx[edge], q,
                           fxpParam);
            if (edge == 0) {
                DefinePoint(0, fxpParam, pointOffset);
            } else {
                DefinePoint(fxpParam, (edge == 2) ? FXP_ONE - fxpParam : 0,
                            pointOffset);
            }
        }
    }

    SetTessellationParity(processedTessFactors.insideTessFactorParity);
    const int startRing = 1;
    int numRings = (processedTessFactors.numPointsForInsideTessFactor >> 1);
    for (int ring = startRing; ring < numRings; ring++) {
        int startPoint = ring;
        int endPoint =
            processedTessFactors.numPointsForInsideTessFactor - 1 - startPoint;

        for (edge = 0; edge < TRI_EDGES; edge++) {
            int parity = edge & 0x1;
            int perpendicularAxisPoint = startPoint;
            FXP fxpPerpParam;
            PlacePointIn1D(processedTessFactors.insideTessFactorCtx,
                           perpendicularAxisPoint, fxpPerpParam);
            fxpPerpParam *= FXP_TWO_THIRDS;

            fxpPerpParam = (fxpPerpParam + FXP_ONE_HALF) >> FXP_FRACTION_BITS;
            for (int p = startPoint; p < endPoint; p++, pointOffset++) {
                FXP fxpParam;
                int q = (parity) ? p : endPoint - (p - startPoint);

                PlacePointIn1D(processedTessFactors.insideTessFactorCtx, q,
                               fxpParam);

                const unsigned int deriv = 2;
                switch (edge) {
                case 0:
                    DefinePoint(fxpPerpParam,
                                fxpParam - (fxpPerpParam + 1) / deriv,
                                pointOffset);
                    break;
                case 1:
                    DefinePoint(fxpParam - (fxpPerpParam + 1) / deriv,
                                fxpPerpParam, pointOffset);
                    break;
                case 2:
                    DefinePoint(fxpParam - (fxpPerpParam + 1) / deriv,
                                FXP_ONE -
                                    (fxpParam - (fxpPerpParam + 1) / deriv) -
                                    fxpPerpParam,
                                pointOffset);
                    break;
                }
            }
        }
    }
    if (!Odd()) {

        DefinePoint(FXP_ONE_THIRD, FXP_ONE_THIRD, pointOffset);
    }
}

void CHWTessellator::TriGenerateConnectivity(
    thread const PROCESSED_TESS_FACTORS_TRI &processedTessFactors)
{

    const int startRing = 1;
    int numRings =
        ((processedTessFactors.numPointsForInsideTessFactor + 1) >> 1);
    thread const TESS_FACTOR_CONTEXT *outsideTessFactorCtx[TRI_EDGES] = {
        &processedTessFactors.outsideTessFactorCtx[Ueq0],
        &processedTessFactors.outsideTessFactorCtx[Veq0],
        &processedTessFactors.outsideTessFactorCtx[Weq0]};
    TESSELLATOR_PARITY outsideTessFactorParity[TRI_EDGES] = {
        processedTessFactors.outsideTessFactorParity[Ueq0],
        processedTessFactors.outsideTessFactorParity[Veq0],
        processedTessFactors.outsideTessFactorParity[Weq0]};
    int numPointsForOutsideEdge[TRI_EDGES] = {
        processedTessFactors.numPointsForOutsideEdge[Ueq0],
        processedTessFactors.numPointsForOutsideEdge[Veq0],
        processedTessFactors.numPointsForOutsideEdge[Weq0]};

    int insideEdgePointBaseOffset =
        processedTessFactors.insideEdgePointBaseOffset;
    int outsideEdgePointBaseOffset = 0;
    int edge;
    for (int ring = startRing; ring < numRings; ring++) {
        int numPointsForInsideEdge =
            processedTessFactors.numPointsForInsideTessFactor - 2 * ring;
        int edge0InsidePointBaseOffset = insideEdgePointBaseOffset;
        int edge0OutsidePointBaseOffset = outsideEdgePointBaseOffset;
        for (edge = 0; edge < TRI_EDGES; edge++) {
            int numTriangles =
                numPointsForInsideEdge + numPointsForOutsideEdge[edge] - 2;

            int insideBaseOffset;
            int outsideBaseOffset;
            if (edge == 2) {
                m_IndexPatchContext.insidePointIndexDeltaToRealValue =
                    insideEdgePointBaseOffset;
                m_IndexPatchContext.insidePointIndexBadValue =
                    numPointsForInsideEdge - 1;
                m_IndexPatchContext.insidePointIndexReplacementValue =
                    edge0InsidePointBaseOffset;
                m_IndexPatchContext.outsidePointIndexPatchBase =
                    m_IndexPatchContext.insidePointIndexBadValue + 1;
                m_IndexPatchContext.outsidePointIndexDeltaToRealValue =
                    outsideEdgePointBaseOffset -
                    m_IndexPatchContext.outsidePointIndexPatchBase;
                m_IndexPatchContext.outsidePointIndexBadValue =
                    m_IndexPatchContext.outsidePointIndexPatchBase +
                    numPointsForOutsideEdge[edge] - 1;
                m_IndexPatchContext.outsidePointIndexReplacementValue =
                    edge0OutsidePointBaseOffset;
                SetUsingPatchedIndices(true);
                insideBaseOffset = 0;
                outsideBaseOffset =
                    m_IndexPatchContext.outsidePointIndexPatchBase;
            } else {
                insideBaseOffset = insideEdgePointBaseOffset;
                outsideBaseOffset = outsideEdgePointBaseOffset;
            }
            if (ring == startRing) {
                StitchTransition(
                    m_NumIndices, insideBaseOffset,
                    processedTessFactors.insideTessFactorCtx
                        .numHalfTessFactorPoints,
                    processedTessFactors.insideTessFactorParity,
                    outsideBaseOffset,
                    outsideTessFactorCtx[edge]->numHalfTessFactorPoints,
                    outsideTessFactorParity[edge]);
            } else {
                StitchRegular(true, DIAGONALS_MIRRORED, m_NumIndices,
                              numPointsForInsideEdge, insideBaseOffset,
                              outsideBaseOffset);
            }
            if (2 == edge) {
                SetUsingPatchedIndices(false);
            }
            m_NumIndices += numTriangles * 3;
            outsideEdgePointBaseOffset += numPointsForOutsideEdge[edge] - 1;
            insideEdgePointBaseOffset += numPointsForInsideEdge - 1;
            numPointsForOutsideEdge[edge] = numPointsForInsideEdge;
        }
        if (startRing == ring) {
            for (edge = 0; edge < TRI_EDGES; edge++) {
                outsideTessFactorCtx[edge] =
                    &processedTessFactors.insideTessFactorCtx;
                outsideTessFactorParity[edge] =
                    processedTessFactors.insideTessFactorParity;
            }
        }
    }
    if (Odd()) {

        DefineClockwiseTriangle(outsideEdgePointBaseOffset,
                                outsideEdgePointBaseOffset + 1,
                                outsideEdgePointBaseOffset + 2, m_NumIndices);
        m_NumIndices += 3;
    }
}

void CHWTessellator::TessellateIsoLineDomain(float TessFactor_V_LineDensity,
                                             float TessFactor_U_LineDetail)
{
    PROCESSED_TESS_FACTORS_ISOLINE processedTessFactors;
    IsoLineProcessTessFactors(TessFactor_V_LineDensity, TessFactor_U_LineDetail,
                              processedTessFactors);
    if (processedTessFactors.bPatchCulled) {
        m_NumPoints = 0;
        m_NumIndices = 0;
        return;
    }
    IsoLineGeneratePoints(processedTessFactors);
    IsoLineGenerateConnectivity(processedTessFactors);
}

void CHWTessellator::IsoLineProcessTessFactors(
    float TessFactor_V_LineDensity, float TessFactor_U_LineDetail,
    thread PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors)
{

    if (!(TessFactor_V_LineDensity > 0) || !(TessFactor_U_LineDetail > 0)) {
        processedTessFactors.bPatchCulled = true;
        return;
    } else {
        processedTessFactors.bPatchCulled = false;
    }

    float lowerBound, upperBound;
    switch (m_originalPartitioning) {
    case D3D11_TESSELLATOR_PARTITIONING_INTEGER:
    case D3D11_TESSELLATOR_PARTITIONING_POW2:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_EVEN:
        lowerBound = D3D11_TESSELLATOR_MIN_EVEN_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_EVEN_TESSELLATION_FACTOR;
        break;

    case D3D11_TESSELLATOR_PARTITIONING_FRACTIONAL_ODD:
        lowerBound = D3D11_TESSELLATOR_MIN_ODD_TESSELLATION_FACTOR;
        upperBound = D3D11_TESSELLATOR_MAX_ODD_TESSELLATION_FACTOR;
        break;
    }

    TessFactor_V_LineDensity = d3d_min(
        D3D11_TESSELLATOR_MAX_ISOLINE_DENSITY_TESSELLATION_FACTOR,
        d3d_max(D3D11_TESSELLATOR_MIN_ISOLINE_DENSITY_TESSELLATION_FACTOR,
                TessFactor_V_LineDensity));
    TessFactor_U_LineDetail =
        d3d_min(upperBound, d3d_max(lowerBound, TessFactor_U_LineDetail));

    m_NumPoints = 0;
    m_NumIndices = 0;

    if (HWIntegerPartitioning()) {
        TessFactor_U_LineDetail = ceil(TessFactor_U_LineDetail);
        processedTessFactors.lineDetailParity = isEven(TessFactor_U_LineDetail)
                                                    ? TESSELLATOR_PARITY_EVEN
                                                    : TESSELLATOR_PARITY_ODD;
    } else {
        processedTessFactors.lineDetailParity = m_originalParity;
    }

    FXP fxpTessFactor_U_LineDetail = floatToFixed(TessFactor_U_LineDetail);

    SetTessellationParity(processedTessFactors.lineDetailParity);

    ComputeTessFactorContext(fxpTessFactor_U_LineDetail,
                             processedTessFactors.lineDetailTessFactorCtx);
    processedTessFactors.numPointsPerLine =
        NumPointsForTessFactor(fxpTessFactor_U_LineDetail);

    OverridePartitioning(D3D11_TESSELLATOR_PARTITIONING_INTEGER);

    TessFactor_V_LineDensity = ceil(TessFactor_V_LineDensity);
    processedTessFactors.lineDensityParity = isEven(TessFactor_V_LineDensity)
                                                 ? TESSELLATOR_PARITY_EVEN
                                                 : TESSELLATOR_PARITY_ODD;
    SetTessellationParity(processedTessFactors.lineDensityParity);
    FXP fxpTessFactor_V_LineDensity = floatToFixed(TessFactor_V_LineDensity);
    ComputeTessFactorContext(fxpTessFactor_V_LineDensity,
                             processedTessFactors.lineDensityTessFactorCtx);

    processedTessFactors.numLines =
        NumPointsForTessFactor(fxpTessFactor_V_LineDensity) - 1;

    RestorePartitioning();

    m_NumPoints =
        processedTessFactors.numPointsPerLine * processedTessFactors.numLines;
    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_POINT) {
        m_NumIndices = m_NumPoints;
    } else {
        m_NumIndices = processedTessFactors.numLines *
                       (processedTessFactors.numPointsPerLine - 1) * 2;
    }
}

void CHWTessellator::IsoLineGeneratePoints(
    thread const PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors)
{
    int line, pointOffset;
    for (line = 0, pointOffset = 0; line < processedTessFactors.numLines;
         line++) {
        for (int point = 0; point < processedTessFactors.numPointsPerLine;
             point++) {
            FXP fxpU, fxpV;
            SetTessellationParity(processedTessFactors.lineDensityParity);
            PlacePointIn1D(processedTessFactors.lineDensityTessFactorCtx, line,
                           fxpV);

            SetTessellationParity(processedTessFactors.lineDetailParity);
            PlacePointIn1D(processedTessFactors.lineDetailTessFactorCtx, point,
                           fxpU);

            DefinePoint(fxpU, fxpV, pointOffset++);
        }
    }
}

void CHWTessellator::IsoLineGenerateConnectivity(
    thread const PROCESSED_TESS_FACTORS_ISOLINE &processedTessFactors)
{
    int line, pointOffset, indexOffset;
    if (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_POINT) {
        for (line = 0, pointOffset = 0, indexOffset = 0;
             line < processedTessFactors.numLines; line++) {
            for (int point = 0; point < processedTessFactors.numPointsPerLine;
                 point++) {
                DefineIndex(pointOffset++, indexOffset++);
            }
        }
    } else {
        for (line = 0, pointOffset = 0, indexOffset = 0;
             line < processedTessFactors.numLines; line++) {
            for (int point = 0; point < processedTessFactors.numPointsPerLine;
                 point++) {
                if (point > 0) {
                    DefineIndex(pointOffset - 1, indexOffset++);
                    DefineIndex(pointOffset, indexOffset++);
                }
                pointOffset++;
            }
        }
    }
}

int CHWTessellator::GetPointCount()
{
    return m_NumPoints;
}

int CHWTessellator::GetIndexCount()
{
    return m_NumIndices;
}

device DOMAIN_POINT *CHWTessellator::GetPoints()
{
    return m_Point;
}

device int *CHWTessellator::GetIndices()
{
    return m_Index;
}

int CHWTessellator::DefinePoint(FXP fxpU, FXP fxpV, int pointStorageOffset)
{

    m_Point[pointStorageOffset].u = fixedToFloat(fxpU);
    m_Point[pointStorageOffset].v = fixedToFloat(fxpV);
    return pointStorageOffset;
}

void CHWTessellator::DefineIndex(int index, int indexStorageOffset)
{
    index = PatchIndexValue(index);

    m_Index[indexStorageOffset] = index;
}

void CHWTessellator::DefineClockwiseTriangle(int index0, int index1, int index2,
                                             int indexStorageBaseOffset)
{

    DefineIndex(index0, indexStorageBaseOffset);
    bool bWantClockwise =
        (m_outputPrimitive == D3D11_TESSELLATOR_OUTPUT_TRIANGLE_CW) ? true
                                                                    : false;
    if (bWantClockwise) {
        DefineIndex(index1, indexStorageBaseOffset + 1);
        DefineIndex(index2, indexStorageBaseOffset + 2);
    } else {
        DefineIndex(index2, indexStorageBaseOffset + 1);
        DefineIndex(index1, indexStorageBaseOffset + 2);
    }
}

void CHWTessellator::DumpAllPoints()
{
    for (int p = 0; p < m_NumPoints; p++) {
        DefineIndex(p, m_NumIndices++);
    }
}

void CHWTessellator::DumpAllPointsAsInOrderLineList()
{
    for (int p = 1; p < m_NumPoints; p++) {
        DefineIndex(p - 1, m_NumIndices++);
        DefineIndex(p, m_NumIndices++);
    }
}

int RemoveMSB(int val)
{
    int check;
    if (val <= 0x0000ffff) {
        check = (val <= 0x000000ff) ? 0x00000080 : 0x00008000;
    } else {
        check = (val <= 0x00ffffff) ? 0x00800000 : 0x80000000;
    }
    for (int i = 0; i < 8; i++, check >>= 1) {
        if (val & check) {
            return (val & ~check);
        }
    }
    return 0;
}

int CHWTessellator::NumPointsForTessFactor(FXP fxpTessFactor)
{
    int numPoints;
    if (Odd()) {
        numPoints = (fxpCeil(FXP_ONE_HALF + (fxpTessFactor + 1) / 2) * 2) >>
                    FXP_FRACTION_BITS;
    } else {
        numPoints =
            ((fxpCeil((fxpTessFactor + 1) / 2) * 2) >> FXP_FRACTION_BITS) + 1;
    }
    return numPoints;
}

void CHWTessellator::ComputeTessFactorContext(
    FXP fxpTessFactor, thread TESS_FACTOR_CONTEXT &TessFactorCtx)
{
    FXP fxpHalfTessFactor = (fxpTessFactor + 1) / 2;
    if (Odd() || (fxpHalfTessFactor == FXP_ONE_HALF)) {
        fxpHalfTessFactor += FXP_ONE_HALF;
    }
    FXP fxpFloorHalfTessFactor = fxpFloor(fxpHalfTessFactor);
    FXP fxpCeilHalfTessFactor = fxpCeil(fxpHalfTessFactor);
    TessFactorCtx.fxpHalfTessFactorFraction =
        fxpHalfTessFactor - fxpFloorHalfTessFactor;

    TessFactorCtx.numHalfTessFactorPoints =
        (fxpCeilHalfTessFactor >> FXP_FRACTION_BITS);
    if (fxpCeilHalfTessFactor == fxpFloorHalfTessFactor) {
        TessFactorCtx.splitPointOnFloorHalfTessFactor =
            TessFactorCtx.numHalfTessFactorPoints + 1;
    } else if (Odd()) {
        if (fxpFloorHalfTessFactor == FXP_ONE) {
            TessFactorCtx.splitPointOnFloorHalfTessFactor = 0;
        } else {

            TessFactorCtx.splitPointOnFloorHalfTessFactor =
                (RemoveMSB((fxpFloorHalfTessFactor >> FXP_FRACTION_BITS) - 1)
                 << 1) +
                1;
        }
    } else {

        TessFactorCtx.splitPointOnFloorHalfTessFactor =
            (RemoveMSB(fxpFloorHalfTessFactor >> FXP_FRACTION_BITS) << 1) + 1;
    }
    int numFloorSegments = (fxpFloorHalfTessFactor * 2) >> FXP_FRACTION_BITS;
    int numCeilSegments = (fxpCeilHalfTessFactor * 2) >> FXP_FRACTION_BITS;
    if (Odd()) {
        numFloorSegments -= 1;
        numCeilSegments -= 1;
    }
    TessFactorCtx.fxpInvNumSegmentsOnFloorTessFactor =
        s_fixedReciprocal[numFloorSegments];
    TessFactorCtx.fxpInvNumSegmentsOnCeilTessFactor =
        s_fixedReciprocal[numCeilSegments];
}

void CHWTessellator::PlacePointIn1D(
    thread const TESS_FACTOR_CONTEXT &TessFactorCtx, int point,
    thread FXP &fxpLocation)
{
    bool bFlip;
    if (point >= TessFactorCtx.numHalfTessFactorPoints) {
        point = (TessFactorCtx.numHalfTessFactorPoints << 1) - point;
        if (Odd()) {
            point -= 1;
        }
        bFlip = true;
    } else {
        bFlip = false;
    }
    if (point == TessFactorCtx.numHalfTessFactorPoints) {
        fxpLocation = FXP_ONE_HALF;
        return;
    }
    unsigned int indexOnCeilHalfTessFactor = point;
    unsigned int indexOnFloorHalfTessFactor = indexOnCeilHalfTessFactor;
    if (point > TessFactorCtx.splitPointOnFloorHalfTessFactor) {
        indexOnFloorHalfTessFactor -= 1;
    }

    FXP fxpLocationOnFloorHalfTessFactor =
        indexOnFloorHalfTessFactor *
        TessFactorCtx.fxpInvNumSegmentsOnFloorTessFactor;
    FXP fxpLocationOnCeilHalfTessFactor =
        indexOnCeilHalfTessFactor *
        TessFactorCtx.fxpInvNumSegmentsOnCeilTessFactor;

    fxpLocation = fxpLocationOnFloorHalfTessFactor *
                      (FXP_ONE - TessFactorCtx.fxpHalfTessFactorFraction) +
                  fxpLocationOnCeilHalfTessFactor *
                      (TessFactorCtx.fxpHalfTessFactorFraction);
    fxpLocation = (fxpLocation + FXP_ONE_HALF) >> FXP_FRACTION_BITS;

    if (bFlip) {
        fxpLocation = FXP_ONE - fxpLocation;
    }
}

void CHWTessellator::StitchRegular(bool bTrapezoid, DIAGONALS diagonals,
                                   int baseIndexOffset, int numInsideEdgePoints,
                                   int insideEdgePointBaseOffset,
                                   int outsideEdgePointBaseOffset)
{
    int insidePoint = insideEdgePointBaseOffset;
    int outsidePoint = outsideEdgePointBaseOffset;
    if (bTrapezoid) {
        DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                baseIndexOffset);
        baseIndexOffset += 3;
        outsidePoint++;
    }
    int p;
    switch (diagonals) {
    case DIAGONALS_INSIDE_TO_OUTSIDE:

        for (p = 0; p < numInsideEdgePoints - 1; p++) {
            DefineClockwiseTriangle(insidePoint, outsidePoint, outsidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;

            DefineClockwiseTriangle(insidePoint, outsidePoint + 1,
                                    insidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        }
        break;
    case DIAGONALS_INSIDE_TO_OUTSIDE_EXCEPT_MIDDLE:

        for (p = 0; p < numInsideEdgePoints / 2 - 1; p++) {
            DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            DefineClockwiseTriangle(insidePoint, outsidePoint + 1,
                                    insidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        }

        DefineClockwiseTriangle(outsidePoint, insidePoint + 1, insidePoint,
                                baseIndexOffset);
        baseIndexOffset += 3;
        DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint + 1,
                                baseIndexOffset);
        baseIndexOffset += 3;
        insidePoint++;
        outsidePoint++;
        p += 2;

        for (; p < numInsideEdgePoints; p++) {
            DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            DefineClockwiseTriangle(insidePoint, outsidePoint + 1,
                                    insidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        }
        break;
    case DIAGONALS_MIRRORED:

        for (p = 0; p < numInsideEdgePoints / 2; p++) {
            DefineClockwiseTriangle(outsidePoint, insidePoint + 1, insidePoint,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            DefineClockwiseTriangle(outsidePoint, outsidePoint + 1,
                                    insidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        }

        for (; p < numInsideEdgePoints - 1; p++) {
            DefineClockwiseTriangle(insidePoint, outsidePoint, outsidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            DefineClockwiseTriangle(insidePoint, outsidePoint + 1,
                                    insidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        }
        break;
    }
    if (bTrapezoid) {
        DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                baseIndexOffset);
        baseIndexOffset += 3;
    }
}

void CHWTessellator::StitchTransition(
    int baseIndexOffset, int insideEdgePointBaseOffset,
    int insideNumHalfTessFactorPoints,
    TESSELLATOR_PARITY insideEdgeTessFactorParity,
    int outsideEdgePointBaseOffset, int outsideNumHalfTessFactorPoints,
    TESSELLATOR_PARITY outsideTessFactorParity)
{

    const int finalPointPositionTable[33] = {
        0, 32, 16, 8,  17, 4,  18, 9,  19, 2,  20, 10, 21, 5,  22, 11, 23,
        1, 24, 12, 25, 6,  26, 13, 27, 3,  28, 14, 29, 7,  30, 15, 31};

    const int loopStart[33] = {1, 1, 17, 9, 9, 5, 5, 5, 5, 3, 3,
                               3, 3, 3,  3, 3, 3, 2, 2, 2, 2, 2,
                               2, 2, 2,  2, 2, 2, 2, 2, 2, 2, 2};

    const int loopEnd[33] = {0,  0,  17, 17, 25, 25, 25, 25, 29, 29, 29,
                             29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31,
                             31, 31, 31, 31, 31, 31, 31, 31, 31, 31, 32};

    if (TESSELLATOR_PARITY_ODD == insideEdgeTessFactorParity) {
        insideNumHalfTessFactorPoints -= 1;
    }
    if (TESSELLATOR_PARITY_ODD == outsideTessFactorParity) {
        outsideNumHalfTessFactorPoints -= 1;
    }

    int outsidePoint = outsideEdgePointBaseOffset;
    int insidePoint = insideEdgePointBaseOffset;

    int iStart = min(loopStart[insideNumHalfTessFactorPoints],
                     loopStart[outsideNumHalfTessFactorPoints]);
    int iEnd = max(loopEnd[insideNumHalfTessFactorPoints],
                   loopEnd[outsideNumHalfTessFactorPoints]);

    if (finalPointPositionTable[0] < outsideNumHalfTessFactorPoints) {

        DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                baseIndexOffset);
        baseIndexOffset += 3;
        outsidePoint++;
    }

    for (int i = iStart; i <= iEnd; i++) {
        if ((finalPointPositionTable[i] < insideNumHalfTessFactorPoints)) {

            DefineClockwiseTriangle(insidePoint, outsidePoint, insidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
        }
        if ((finalPointPositionTable[i] < outsideNumHalfTessFactorPoints)) {

            DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            outsidePoint++;
        }
    }

    if ((insideEdgeTessFactorParity != outsideTessFactorParity) ||
        (insideEdgeTessFactorParity == TESSELLATOR_PARITY_ODD)) {
        if (insideEdgeTessFactorParity == outsideTessFactorParity) {

            DefineClockwiseTriangle(insidePoint, outsidePoint, insidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            DefineClockwiseTriangle(insidePoint + 1, outsidePoint,
                                    outsidePoint + 1, baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
            outsidePoint++;
        } else if (TESSELLATOR_PARITY_EVEN == insideEdgeTessFactorParity) {

            DefineClockwiseTriangle(insidePoint, outsidePoint, outsidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            outsidePoint++;
        } else {

            DefineClockwiseTriangle(insidePoint, outsidePoint, insidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
        }
    }

    for (int i = iEnd; i >= iStart; i--) {
        if ((finalPointPositionTable[i] < outsideNumHalfTessFactorPoints)) {

            DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            outsidePoint++;
        }
        if ((finalPointPositionTable[i] < insideNumHalfTessFactorPoints)) {

            DefineClockwiseTriangle(insidePoint, outsidePoint, insidePoint + 1,
                                    baseIndexOffset);
            baseIndexOffset += 3;
            insidePoint++;
        }
    }

    if ((finalPointPositionTable[0] < outsideNumHalfTessFactorPoints)) {
        DefineClockwiseTriangle(outsidePoint, outsidePoint + 1, insidePoint,
                                baseIndexOffset);
        baseIndexOffset += 3;
        outsidePoint++;
    }
}

int CHWTessellator::PatchIndexValue(int index)
{
    if (m_bUsingPatchedIndices) {
        if (index >= m_IndexPatchContext.outsidePointIndexPatchBase) {
            if (index == m_IndexPatchContext.outsidePointIndexBadValue) {
                index = m_IndexPatchContext.outsidePointIndexReplacementValue;
            } else {
                index += m_IndexPatchContext.outsidePointIndexDeltaToRealValue;
            }
        } else {
            if (index == m_IndexPatchContext.insidePointIndexBadValue) {
                index = m_IndexPatchContext.insidePointIndexReplacementValue;
            } else {
                index += m_IndexPatchContext.insidePointIndexDeltaToRealValue;
            }
        }
    } else if (m_bUsingPatchedIndices2) {
        if (index >= m_IndexPatchContext2.baseIndexToInvert) {
            if (index == m_IndexPatchContext2.cornerCaseBadValue) {
                index = m_IndexPatchContext2.cornerCaseReplacementValue;
            } else {
                index = m_IndexPatchContext2.indexInversionEndPoint - index;
            }
        } else if (index == m_IndexPatchContext2.cornerCaseBadValue) {
            index = m_IndexPatchContext2.cornerCaseReplacementValue;
        }
    }
    return index;
}

#undef min
#undef max
} // namespace thufur_tess
