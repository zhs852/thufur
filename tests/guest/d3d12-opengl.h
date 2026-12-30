// The OpenGL Compatibility Pack carries no software renderer, so each case
// checks exact values.
#include <string.h>
#include <gl/GL.h>

typedef char GLchar;
typedef ptrdiff_t GLsizeiptr;
typedef ptrdiff_t GLintptr;
#define GL_ARRAY_BUFFER 0x8892
#define GL_STATIC_DRAW 0x88E4
#define GL_FRAGMENT_SHADER 0x8B30
#define GL_VERTEX_SHADER 0x8B31
#define GL_COMPILE_STATUS 0x8B81
#define GL_LINK_STATUS 0x8B82
#define GL_SHADING_LANGUAGE_VERSION 0x8B8C
#define GL_FRAMEBUFFER 0x8D40
#define GL_RENDERBUFFER 0x8D41
#define GL_COLOR_ATTACHMENT0 0x8CE0
#define GL_DEPTH_ATTACHMENT 0x8D00
#define GL_DEPTH_COMPONENT24 0x81A6
#define GL_FRAMEBUFFER_COMPLETE 0x8CD5
#define GL_READ_FRAMEBUFFER 0x8CA8
#define GL_DRAW_FRAMEBUFFER 0x8CA9
#define GL_GEOMETRY_SHADER 0x8DD9
#define GL_TRANSFORM_FEEDBACK_BUFFER 0x8C8E
#define GL_INTERLEAVED_ATTRIBS 0x8C8C
#define GL_RASTERIZER_DISCARD 0x8C89
#define GL_UNIFORM_BUFFER 0x8A11
#define GL_SRGB8_ALPHA8 0x8C43
#define GL_FRAMEBUFFER_SRGB 0x8DB9

#define GL_FUNCTIONS(X)                                                        \
    X(GLuint, glCreateShader, (GLenum))                                        \
    X(void, glShaderSource,                                                    \
      (GLuint, GLsizei, const GLchar *const *, const GLint *))                 \
    X(void, glCompileShader, (GLuint))                                         \
    X(void, glGetShaderiv, (GLuint, GLenum, GLint *))                          \
    X(void, glGetShaderInfoLog, (GLuint, GLsizei, GLsizei *, GLchar *))        \
    X(GLuint, glCreateProgram, (void))                                         \
    X(void, glAttachShader, (GLuint, GLuint))                                  \
    X(void, glBindAttribLocation, (GLuint, GLuint, const GLchar *))            \
    X(void, glLinkProgram, (GLuint))                                           \
    X(void, glGetProgramiv, (GLuint, GLenum, GLint *))                         \
    X(void, glUseProgram, (GLuint))                                            \
    X(GLint, glGetUniformLocation, (GLuint, const GLchar *))                   \
    X(void, glUniform4f, (GLint, GLfloat, GLfloat, GLfloat, GLfloat))          \
    X(void, glGenBuffers, (GLsizei, GLuint *))                                 \
    X(void, glBindBuffer, (GLenum, GLuint))                                    \
    X(void, glBufferData, (GLenum, GLsizeiptr, const void *, GLenum))          \
    X(void, glVertexAttribPointer,                                             \
      (GLuint, GLint, GLenum, GLboolean, GLsizei, const void *))               \
    X(void, glEnableVertexAttribArray, (GLuint))                               \
    X(void, glGenFramebuffers, (GLsizei, GLuint *))                            \
    X(void, glBindFramebuffer, (GLenum, GLuint))                               \
    X(void, glFramebufferTexture2D, (GLenum, GLenum, GLenum, GLuint, GLint))   \
    X(void, glGenRenderbuffers, (GLsizei, GLuint *))                           \
    X(void, glBindRenderbuffer, (GLenum, GLuint))                              \
    X(void, glRenderbufferStorage, (GLenum, GLenum, GLsizei, GLsizei))         \
    X(void, glFramebufferRenderbuffer, (GLenum, GLenum, GLenum, GLuint))       \
    X(GLenum, glCheckFramebufferStatus, (GLenum))                              \
    X(void, glGenerateMipmap, (GLenum))                                        \
    X(void, glBlitFramebuffer,                                                 \
      (GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield,     \
       GLenum))                                                                \
    X(void, glRenderbufferStorageMultisample,                                  \
      (GLenum, GLsizei, GLenum, GLsizei, GLsizei))                             \
    X(void, glTransformFeedbackVaryings,                                       \
      (GLuint, GLsizei, const GLchar *const *, GLenum))                        \
    X(void, glBeginTransformFeedback, (GLenum))                                \
    X(void, glEndTransformFeedback, (void))                                    \
    X(void, glBindBufferBase, (GLenum, GLuint, GLuint))                        \
    X(void, glGetBufferSubData, (GLenum, GLintptr, GLsizeiptr, void *))        \
    X(GLuint, glGetUniformBlockIndex, (GLuint, const GLchar *))                \
    X(void, glUniformBlockBinding, (GLuint, GLuint, GLuint))                   \
    X(void, glDrawArraysInstanced, (GLenum, GLint, GLsizei, GLsizei))

#define GL_DECLARE(result, name, parameters)                                   \
    static result(APIENTRY *name) parameters;
GL_FUNCTIONS(GL_DECLARE)

static int gl_mismatches;

static void gl_check(const char *what)
{
    GLenum error = glGetError();
    if (error != GL_NO_ERROR) {
        printf("gl-error,%s,%04x\n", what, error);
        ExitProcess(1);
    }
}

static GLuint gl_shader(GLenum kind, const char *source)
{
    GLuint shader = glCreateShader(kind);
    glShaderSource(shader, 1, &source, nullptr);
    glCompileShader(shader);
    GLint ok = 0;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[512] = {};
        glGetShaderInfoLog(shader, sizeof(log), nullptr, log);
        printf("gl-compile,%s\n", log);
        ExitProcess(1);
    }
    return shader;
}

static GLuint gl_program(const char *vertex, const char *fragment,
                         const char *geometry = nullptr,
                         const char *captured = nullptr)
{
    GLuint program = glCreateProgram();
    glAttachShader(program, gl_shader(GL_VERTEX_SHADER, vertex));
    glAttachShader(program, gl_shader(GL_FRAGMENT_SHADER, fragment));
    if (geometry) {
        glAttachShader(program, gl_shader(GL_GEOMETRY_SHADER, geometry));
    }
    if (captured) {
        glTransformFeedbackVaryings(program, 1, &captured,
                                    GL_INTERLEAVED_ATTRIBS);
    }
    glBindAttribLocation(program, 0, "position");
    glLinkProgram(program);
    GLint ok = 0;
    glGetProgramiv(program, GL_LINK_STATUS, &ok);
    if (!ok) {
        printf("gl-link,0\n");
        ExitProcess(1);
    }
    return program;
}

static void gl_pixel(const char *name, int x, int y, unsigned expected)
{
    unsigned char rgba[4] = {};
    glReadPixels(x, y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    gl_check(name);
    unsigned got =
        (unsigned)rgba[0] << 24 | rgba[1] << 16 | rgba[2] << 8 | rgba[3];
    gl_mismatches += got != expected;
    printf("gl-pixel,%s,%d,%d,%08x,%d\n", name, x, y, got, got == expected);
}

static void gl_positions(const float *positions, int count)
{
    glBufferData(GL_ARRAY_BUFFER, count * 3 * sizeof(float), positions,
                 GL_STATIC_DRAW);
    glVertexAttribPointer(0, 3, GL_FLOAT, GL_FALSE, 0, nullptr);
}

static void gl_quad_positions(float x0, float y0, float x1, float y1, float z)
{
    const float positions[] = {x0, y0, z, x1, y0, z, x0, y1, z,
                               x0, y1, z, x1, y0, z, x1, y1, z};
    gl_positions(positions, 6);
}

static void gl_quad(float x0, float y0, float x1, float y1, float z)
{
    gl_quad_positions(x0, y0, x1, y1, z);
    glDrawArrays(GL_TRIANGLES, 0, 6);
    gl_check("draw");
}

static GLuint gl_target(GLenum format, GLsizei samples, GLsizei size)
{
    GLuint target = 0, color = 0;
    glGenFramebuffers(1, &target);
    glBindFramebuffer(GL_FRAMEBUFFER, target);
    if (samples) {
        glGenRenderbuffers(1, &color);
        glBindRenderbuffer(GL_RENDERBUFFER, color);
        glRenderbufferStorageMultisample(GL_RENDERBUFFER, samples, format, size,
                                         size);
        glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                                  GL_RENDERBUFFER, color);
    } else {
        glGenTextures(1, &color);
        glBindTexture(GL_TEXTURE_2D, color);
        glTexImage2D(GL_TEXTURE_2D, 0, format, size, size, 0, GL_RGBA,
                     GL_UNSIGNED_BYTE, nullptr);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                               GL_TEXTURE_2D, color, 0);
    }
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
        printf("gl-framebuffer,%04x,%d\n", format, samples);
        ExitProcess(1);
    }
    return target;
}

static void gl_blit(GLuint from, GLint size, GLuint to)
{
    glBindFramebuffer(GL_READ_FRAMEBUFFER, from);
    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, to);
    glBlitFramebuffer(0, 0, size, size, 0, 0, 64, 64, GL_COLOR_BUFFER_BIT,
                      GL_NEAREST);
    glBindFramebuffer(GL_FRAMEBUFFER, to);
    gl_check("blit");
}

/// Checks the extensions Mesa's GL 4.3 gate requires; core profiles require
/// glGetStringi.
static void gl_lacks(const char *label, bool core)
{
    static const char *const wanted[] = {
        "GL_ARB_ES3_compatibility",
        "GL_ARB_arrays_of_arrays",
        "GL_ARB_compute_shader",
        "GL_ARB_copy_image",
        "GL_ARB_explicit_uniform_location",
        "GL_ARB_fragment_layer_viewport",
        "GL_ARB_framebuffer_no_attachments",
        "GL_ARB_internalformat_query2",
        "GL_ARB_robust_buffer_access_behavior",
        "GL_ARB_shader_image_size",
        "GL_ARB_shader_storage_buffer_object",
        "GL_ARB_stencil_texturing",
        "GL_ARB_texture_buffer_range",
        "GL_ARB_texture_query_levels",
        "GL_ARB_texture_view",
    };
    typedef const GLubyte *(APIENTRY * string_at)(GLenum, GLuint);
    auto string_i = (string_at)wglGetProcAddress("glGetStringi");
    GLint count = 0;
    glGetIntegerv(0x821D /* GL_NUM_EXTENSIONS */, &count);
    const char *all = core ? "" : (const char *)glGetString(GL_EXTENSIONS);
    printf("%s", label);
    for (const char *name : wanted) {
        bool found = false;
        if (core && string_i) {
            for (GLint i = 0; i < count && !found; i++) {
                found = !strcmp((const char *)string_i(GL_EXTENSIONS, i), name);
            }
        } else {
            size_t length = strlen(name);
            const char *at = all;
            while ((at = strstr(at, name)) &&
                   (at[length] != ' ' && at[length] != '\0')) {
                at += length;
            }
            found = at != nullptr;
        }
        if (!found) {
            printf(",%s", name);
        }
    }
    GLint blocks = 0;
    glGetIntegerv(0x8A2B /* GL_MAX_VERTEX_UNIFORM_BLOCKS */, &blocks);
    printf(",blocks=%d\n", blocks);
}

static const char *const GL_POSITION_150 = "#version 150 compatibility\n"
                                           "in vec3 position;"
                                           "void main() {"
                                           " gl_Position = vec4(position, 1.0);"
                                           "}";
static const char *const GL_TINT_150 = "#version 150 compatibility\n"
                                       "uniform vec4 tint;"
                                       "void main() { gl_FragColor = tint; }";

static void opengl()
{
    WNDCLASSA type = {};
    type.style = CS_OWNDC;
    type.lpfnWndProc = DefWindowProcA;
    type.hInstance = GetModuleHandleA(nullptr);
    type.lpszClassName = "thufur-opengl";
    RegisterClassA(&type);
    HWND window = CreateWindowA(type.lpszClassName, "OpenGL",
                                WS_OVERLAPPEDWINDOW | WS_VISIBLE, 0, 0, 160,
                                160, nullptr, nullptr, type.hInstance, nullptr);
    HDC dc = GetDC(window);
    PIXELFORMATDESCRIPTOR format = {};
    format.nSize = sizeof(format);
    format.nVersion = 1;
    format.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
    format.iPixelType = PFD_TYPE_RGBA;
    format.cColorBits = 32;
    format.cDepthBits = 24;
    if (!SetPixelFormat(dc, ChoosePixelFormat(dc, &format), &format)) {
        printf("gl-pixel-format,%lu\n", GetLastError());
        ExitProcess(1);
    }
    HGLRC context = wglCreateContext(dc);
    if (!context || !wglMakeCurrent(dc, context)) {
        printf("gl-context,%lu\n", GetLastError());
        ExitProcess(1);
    }
    printf("gl-renderer,%s\n", (const char *)glGetString(GL_RENDERER));
    printf("gl-version,%s\n", (const char *)glGetString(GL_VERSION));
    printf("gl-shading,%s\n",
           (const char *)glGetString(GL_SHADING_LANGUAGE_VERSION));
    gl_lacks("gl-4.3-lacks", false);
#define GL_RESOLVE(result, name, parameters)                                   \
    name = (result(APIENTRY *) parameters)wglGetProcAddress(#name);            \
    if (!name) {                                                               \
        printf("gl-missing,%s\n", #name);                                      \
        ExitProcess(1);                                                        \
    }
    GL_FUNCTIONS(GL_RESOLVE)

    // A 64x64 framebuffer object with depth, so no window decides pixels.
    GLuint color = 0, depth = 0, target = 0;
    glGenTextures(1, &color);
    glBindTexture(GL_TEXTURE_2D, color);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, 64, 64, 0, GL_RGBA,
                 GL_UNSIGNED_BYTE, nullptr);
    glGenRenderbuffers(1, &depth);
    glBindRenderbuffer(GL_RENDERBUFFER, depth);
    glRenderbufferStorage(GL_RENDERBUFFER, GL_DEPTH_COMPONENT24, 64, 64);
    glGenFramebuffers(1, &target);
    glBindFramebuffer(GL_FRAMEBUFFER, target);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D,
                           color, 0);
    glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT,
                              GL_RENDERBUFFER, depth);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
        printf("gl-framebuffer,0\n");
        ExitProcess(1);
    }
    glViewport(0, 0, 64, 64);
    GLuint vertices = 0;
    glGenBuffers(1, &vertices);
    glBindBuffer(GL_ARRAY_BUFFER, vertices);
    glEnableVertexAttribArray(0);
    gl_check("setup");

    glClearColor(0.25f, 0.4f, 0.8f, 1.0f);
    glClearDepth(1.0);
    glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
    gl_pixel("clear", 2, 2, 0x4066ccff);

    GLuint flat =
        gl_program("attribute vec3 position;"
                   "void main() { gl_Position = vec4(position, 1.0); }",
                   "uniform vec4 tint;"
                   "void main() { gl_FragColor = tint; }");
    glUseProgram(flat);
    GLint tint = glGetUniformLocation(flat, "tint");
    glEnable(GL_DEPTH_TEST);
    glDepthFunc(GL_LESS);
    glUniform4f(tint, 1, 0, 0, 1);
    gl_quad(-1, -1, 0, 1, 0.0f);
    glUniform4f(tint, 0, 1, 0, 1);
    gl_quad(-1, -1, 1, 1, 0.5f);
    gl_pixel("depth-near", 16, 32, 0xff0000ff);
    gl_pixel("depth-far", 48, 32, 0x00ff00ff);
    glDisable(GL_DEPTH_TEST);

    const unsigned char texels[] = {255, 0, 0,   255, 0,   255, 0,   255,
                                    0,   0, 255, 255, 255, 255, 255, 255};
    GLuint image = 0;
    glGenTextures(1, &image);
    glBindTexture(GL_TEXTURE_2D, image);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, 2, 2, 0, GL_RGBA, GL_UNSIGNED_BYTE,
                 texels);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    GLuint sampled =
        gl_program("attribute vec3 position; varying vec2 uv;"
                   "void main() { uv = position.xy * 0.5 + 0.5;"
                   " gl_Position = vec4(position, 1.0); }",
                   "uniform sampler2D image; varying vec2 uv;"
                   "void main() { gl_FragColor = texture2D(image, uv); }");
    glUseProgram(sampled);
    gl_quad(-1, -1, 1, 1, 0.0f);
    gl_pixel("texel-0", 16, 16, 0xff0000ff);
    gl_pixel("texel-1", 48, 16, 0x00ff00ff);
    gl_pixel("texel-2", 16, 48, 0x0000ffff);
    gl_pixel("texel-3", 48, 48, 0xffffffff);

    const unsigned char base[] = {40,  0, 200, 255, 80,  0, 200, 255,
                                  120, 0, 200, 255, 160, 0, 200, 255};
    GLuint mipped = 0;
    glGenTextures(1, &mipped);
    glBindTexture(GL_TEXTURE_2D, mipped);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, 2, 2, 0, GL_RGBA, GL_UNSIGNED_BYTE,
                 base);
    glGenerateMipmap(GL_TEXTURE_2D);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER,
                    GL_NEAREST_MIPMAP_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    glUseProgram(gl_program(GL_POSITION_150,
                            "#version 150 compatibility\n"
                            "uniform sampler2D image;"
                            "void main() {"
                            " gl_FragColor = textureLod(image, vec2(0.5), 1.0);"
                            "}"));
    gl_quad(-1, -1, 1, 1, 0.0f);
    gl_pixel("mip", 8, 8, 0x6400c8ff);

    GLuint halves = gl_target(GL_RGBA8, 0, 32);
    glClearColor(0.2f, 0.4f, 0.6f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_SCISSOR_TEST);
    glScissor(16, 0, 16, 32);
    glClearColor(0.6f, 0.2f, 0.4f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glDisable(GL_SCISSOR_TEST);
    gl_blit(halves, 32, target);
    gl_pixel("blit-left", 16, 32, 0x336699ff);
    gl_pixel("blit-right", 48, 32, 0x993366ff);

    GLuint samples = gl_target(GL_RGBA8, 4, 64);
    glClearColor(0.0f, 0.0f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glUseProgram(flat);
    glUniform4f(tint, 1, 0, 0, 1);
    gl_quad(-1, -1, 0, 1, 0.0f);
    gl_blit(samples, 64, target);
    gl_pixel("resolve-red", 16, 32, 0xff0000ff);
    gl_pixel("resolve-blue", 48, 32, 0x0000ffff);

    GLuint grown = gl_program(
        GL_POSITION_150, GL_TINT_150,
        "#version 150 compatibility\n"
        "layout(points) in;"
        "layout(triangle_strip, max_vertices = 4) out;"
        "void main() {"
        " for (int i = 0; i < 4; i++) {"
        "  gl_Position = gl_in[0].gl_Position + vec4(i % 2 == 0 ? -0.25 :"
        "   0.25, i < 2 ? -0.25 : 0.25, 0.0, 0.0);"
        "  EmitVertex();"
        " }"
        " EndPrimitive();"
        "}");
    glUseProgram(grown);
    glUniform4f(glGetUniformLocation(grown, "tint"), 0, 1, 0, 1);
    glClearColor(0.0f, 0.0f, 0.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    const float point[] = {0.5f, 0.5f, 0.0f};
    gl_positions(point, 1);
    glDrawArrays(GL_POINTS, 0, 1);
    gl_check("geometry");
    gl_pixel("geometry-in", 48, 48, 0x00ff00ff);
    gl_pixel("geometry-out", 16, 16, 0x000000ff);

    GLuint captured =
        gl_program("#version 150 compatibility\n"
                   "in vec3 position; out vec4 captured;"
                   "void main() {"
                   " captured = vec4(position.xy * 2.0, position.z + 1.0,"
                   "  float(gl_VertexID));"
                   " gl_Position = vec4(position, 1.0);"
                   "}",
                   "#version 150 compatibility\n"
                   "void main() { gl_FragColor = vec4(1.0); }",
                   nullptr, "captured");
    GLuint feedback = 0;
    glGenBuffers(1, &feedback);
    glBindBuffer(GL_TRANSFORM_FEEDBACK_BUFFER, feedback);
    glBufferData(GL_TRANSFORM_FEEDBACK_BUFFER, 48, nullptr, GL_STATIC_DRAW);
    glBindBufferBase(GL_TRANSFORM_FEEDBACK_BUFFER, 0, feedback);
    glUseProgram(captured);
    const float points[] = {0.25f, 0.5f,   0.0f,   -1.0f, 0.75f,
                            0.5f,  0.125f, -0.25f, 1.0f};
    gl_positions(points, 3);
    glEnable(GL_RASTERIZER_DISCARD);
    glBeginTransformFeedback(GL_POINTS);
    glDrawArrays(GL_POINTS, 0, 3);
    glEndTransformFeedback();
    glDisable(GL_RASTERIZER_DISCARD);
    float written[12] = {};
    glGetBufferSubData(GL_TRANSFORM_FEEDBACK_BUFFER, 0, sizeof(written),
                       written);
    gl_check("feedback");
    const float expected[12] = {0.5f, 1.0f, 1.0f,  0.0f,  -2.0f, 1.5f,
                                1.5f, 1.0f, 0.25f, -0.5f, 2.0f,  2.0f};
    bool fed = !memcmp(written, expected, sizeof(expected));
    gl_mismatches += !fed;
    printf("gl-feedback,%g,%g,%g,%g,%d\n", written[4], written[5], written[6],
           written[7], fed);

    GLuint instanced = gl_program(
        "#version 150 compatibility\n"
        "in vec3 position;"
        "layout(std140) uniform Colors { vec4 color[2]; };"
        "flat out vec4 shade;"
        "void main() {"
        " shade = color[gl_InstanceID];"
        " gl_Position = vec4(position.x + float(gl_InstanceID), position.yz,"
        "  1.0);"
        "}",
        "#version 150 compatibility\n"
        "flat in vec4 shade;"
        "void main() { gl_FragColor = shade; }");
    glUniformBlockBinding(instanced,
                          glGetUniformBlockIndex(instanced, "Colors"), 1);
    const float colors[] = {1, 1, 0, 1, 0, 1, 1, 1};
    GLuint block = 0;
    glGenBuffers(1, &block);
    glBindBuffer(GL_UNIFORM_BUFFER, block);
    glBufferData(GL_UNIFORM_BUFFER, sizeof(colors), colors, GL_STATIC_DRAW);
    glBindBufferBase(GL_UNIFORM_BUFFER, 1, block);
    glUseProgram(instanced);
    glClear(GL_COLOR_BUFFER_BIT);
    gl_quad_positions(-1, -1, -0.5f, 1, 0.0f);
    glDrawArraysInstanced(GL_TRIANGLES, 0, 6, 2);
    gl_check("instances");
    gl_pixel("instance-0", 8, 32, 0xffff00ff);
    gl_pixel("instance-gap", 24, 32, 0x000000ff);
    gl_pixel("instance-1", 40, 32, 0x00ffffff);

    // Two uniform blocks, which Mesa binds as one constant buffer array that
    // the shader reads at constant elements.
    GLuint pair = gl_program(GL_POSITION_150,
                             "#version 150 compatibility\n"
                             "layout(std140) uniform First { vec4 first; };"
                             "layout(std140) uniform Second { vec4 second; };"
                             "void main() { gl_FragColor = first + second; }");
    const float blocks[2][4] = {{1, 0, 0, 0.5f}, {0, 0, 1, 0.5f}};
    const char *const names[2] = {"First", "Second"};
    for (GLuint n = 0; n < 2; n++) {
        glUniformBlockBinding(pair, glGetUniformBlockIndex(pair, names[n]),
                              2 + n);
        GLuint half = 0;
        glGenBuffers(1, &half);
        glBindBuffer(GL_UNIFORM_BUFFER, half);
        glBufferData(GL_UNIFORM_BUFFER, sizeof(blocks[n]), blocks[n],
                     GL_STATIC_DRAW);
        glBindBufferBase(GL_UNIFORM_BUFFER, 2 + n, half);
    }
    glUseProgram(pair);
    glClear(GL_COLOR_BUFFER_BIT);
    gl_quad(-1, -1, 1, 1, 0.0f);
    gl_pixel("uniform-blocks", 32, 32, 0xff00ffff);

    // Where texture views exist: an R16UI view of an R16F texture, cleared
    // to half 1.0's bits, reads back as 1.0. Mesa renders the view through
    // an R16_UINT render target view of the R16_FLOAT resource.
    typedef void(APIENTRY * storage_2d)(GLenum, GLsizei, GLenum, GLsizei,
                                        GLsizei);
    typedef void(APIENTRY * texture_view)(GLuint, GLenum, GLuint, GLenum,
                                          GLuint, GLuint, GLuint, GLuint);
    typedef void(APIENTRY * clear_uint)(GLenum, GLint, const GLuint *);
    auto storage = (storage_2d)wglGetProcAddress("glTexStorage2D");
    auto view_of = (texture_view)wglGetProcAddress("glTextureView");
    auto clear = (clear_uint)wglGetProcAddress("glClearBufferuiv");
    if (storage && view_of && clear) {
        GLuint half = 0, view = 0, frames[2] = {};
        glGenTextures(1, &half);
        glBindTexture(GL_TEXTURE_2D, half);
        storage(GL_TEXTURE_2D, 1, 0x822d /* GL_R16F */, 4, 4);
        glGenTextures(1, &view);
        view_of(view, GL_TEXTURE_2D, half, 0x8234 /* GL_R16UI */, 0, 1, 0, 1);
        glGenFramebuffers(2, frames);
        glBindFramebuffer(GL_FRAMEBUFFER, frames[0]);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                               GL_TEXTURE_2D, view, 0);
        const GLuint one[4] = {0x3c00, 0, 0, 0};
        clear(0x1800 /* GL_COLOR */, 0, one);
        glBindFramebuffer(GL_FRAMEBUFFER, frames[1]);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                               GL_TEXTURE_2D, half, 0);
        float read = -1;
        glReadPixels(1, 1, 1, 1, 0x1903 /* GL_RED */, GL_FLOAT, &read);
        gl_check("texture-view");
        printf("gl-texture-view,%g,%d\n", read, read == 1.0f);
        gl_mismatches += read != 1.0f;
        glBindFramebuffer(GL_FRAMEBUFFER, target);
    }

    // An sRGB target encodes what the shader writes: 128 is 0.215861.
    gl_target(GL_SRGB8_ALPHA8, 0, 64);
    glEnable(GL_FRAMEBUFFER_SRGB);
    glUseProgram(flat);
    glUniform4f(tint, 0.215861f, 0, 0, 1);
    gl_quad(-1, -1, 1, 1, 0.0f);
    glDisable(GL_FRAMEBUFFER_SRGB);
    gl_pixel("srgb", 8, 8, 0x800000ff);

    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    RECT area = {};
    GetClientRect(window, &area);
    glViewport(0, 0, area.right, area.bottom);
    glUseProgram(0);
    int presented = 0;
    for (int frame = 0; frame < 30; frame++) {
        MSG message;
        while (PeekMessageA(&message, nullptr, 0, 0, PM_REMOVE)) {
            DispatchMessageA(&message);
        }
        glClearColor(frame & 1 ? 1.0f : 0.0f, 0.0f, 1.0f, 1.0f);
        glClear(GL_COLOR_BUFFER_BIT);
        unsigned char rgba[4] = {};
        glReadPixels(1, 1, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
        bool shown = rgba[0] == (frame & 1 ? 255 : 0) && rgba[2] == 255;
        if (!shown) {
            unsigned char again[4] = {};
            glFinish();
            glReadPixels(1, 1, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, again);
            printf("gl-present-miss,%d,%02x%02x%02x%02x,%02x%02x%02x%02x\n",
                   frame, rgba[0], rgba[1], rgba[2], rgba[3], again[0],
                   again[1], again[2], again[3]);
        }
        presented += shown;
        SwapBuffers(dc);
        gl_check("present");
    }
    printf("gl-present,%d\n", presented);
    gl_mismatches += presented != 30;
    printf("gl-done,%d\n", gl_mismatches);
    // A core profile context, as applications such as Blender ask for, at
    // the highest version Mesa gives it.
    typedef HGLRC(WINAPI * create_attributes)(HDC, HGLRC, const int *);
    auto create =
        (create_attributes)wglGetProcAddress("wglCreateContextAttribsARB");
    const int attributes[] = {0x2091, 3, 0x2092, 2, 0x9126, 1, 0};
    HGLRC core = create ? create(dc, nullptr, attributes) : nullptr;
    if (core && wglMakeCurrent(dc, core)) {
        printf("gl-core-version,%s\n", (const char *)glGetString(GL_VERSION));
        gl_lacks("gl-core-4.3-lacks", true);
        wglMakeCurrent(dc, context);
        wglDeleteContext(core);
    } else {
        printf("gl-core-version,none\n");
    }
    wglMakeCurrent(nullptr, nullptr);
    wglDeleteContext(context);
    DestroyWindow(window);
    ExitProcess(gl_mismatches ? 1 : 0);
}
